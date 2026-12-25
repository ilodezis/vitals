//! Ports of `tests/test_scheduler_failures.py` and
//! `tests/test_environment_jobs.py`, plus lock/heartbeat/engine coverage.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::civil::date;
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use vitals_core::alerts_service;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, DbRowHelpers};
use vitals_core::enums::Domain;
use vitals_core::migrate::migrate;
use vitals_core::runtime_settings;
use vitals_runtime::{AppState, RedisHandle};
use vitals_scheduler::{
    clear_jobs, heartbeat_budgets, heartbeat_job_ids, record_scheduler_heartbeat,
    register_all_jobs, register_job_fn, registry_map, run_job_once, run_job_once_at,
    scheduler_heartbeat_age, scheduler_lock, seed_heartbeats, with_scheduler_lock, JobSpec,
    JobTickOutcome, TriggerKind, BUDGET_SLACK_SECONDS, JOB_DEFAULTS_MISFIRE_GRACE_TIME,
    KEEPALIVE_JOB_ID,
};
use vitals_settings::prefs;

fn test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn kw(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn web_config() -> WebConfig {
    WebConfig {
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
    }
}

async fn test_state() -> (Arc<AppState>, Db) {
    let db = Db::connect_memory().await.expect("memory db");
    migrate(&db).await.expect("migrate");
    let redis = RedisHandle::memory();
    let state = AppState::new(db.clone(), redis, CoreConfig::defaults(), web_config());
    (state, db)
}

struct EnvGuard {
    keys: Vec<&'static str>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, &str)]) -> Self {
        for (key, value) in pairs {
            runtime_settings::set_env(key, value);
        }
        Self {
            keys: pairs.iter().map(|(key, _)| *key).collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for key in &self.keys {
            runtime_settings::discard(key);
        }
    }
}

fn clear_environment_jobs() -> EnvGuard {
    EnvGuard::set(&[
        ("VITALS_ENV_STATION_URL", ""),
        ("VITALS_ENV_CUBIC_URL", ""),
        ("VITALS_CUBIC_URL", ""),
        ("VITALS_ENV_POLL_SECONDS", ""),
        ("VITALS_ENV_CUBIC_INTERVAL_SECONDS", ""),
    ])
}

fn register_noop(id: &str, trigger: TriggerKind, trigger_kwargs: Map<String, Value>) {
    vitals_scheduler::register_job(JobSpec {
        id: id.to_string(),
        trigger,
        trigger_kwargs,
        lock_ttl: 300,
        heartbeat: true,
        runner: vitals_scheduler::job_runner(|_state, _run| async { Ok(()) }),
    });
}

// ── Failure alerts ───────────────────────────────────────────────────────────

#[tokio::test]
async fn failing_job_raises_alert_and_does_not_propagate() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, db) = test_state().await;
    register_job_fn(
        "garmin_sync",
        TriggerKind::Interval,
        kw(json!({"hours": 6})),
        300,
        true,
        |_state, _run| async { Err("Garmin said no".to_string()) },
    );

    // must not raise / propagate out of run_job_once as an unhandled failure
    let outcome = run_job_once(&state, "garmin_sync").await.expect("job tick");
    assert_eq!(
        outcome,
        JobTickOutcome::Failed("Garmin said no".to_string())
    );

    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    let failed: Vec<_> = alerts
        .iter()
        .filter(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:garmin_sync"))
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].str("severity").as_deref(), Some("warn"));
    assert!(failed[0]
        .str("message")
        .unwrap_or_default()
        .contains("Garmin said no"));
}

#[tokio::test]
async fn failing_job_message_is_localized() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, db) = test_state().await;
    {
        let mut conn = db.acquire().await.expect("conn");
        let now = vitals_core::timeutils::now_local();
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vitals_core::params!["ui_language", Value::String("ru".to_string()), now, now],
        )
        .await
        .expect("set language");
        conn.commit().await.expect("commit language");
    }
    register_job_fn(
        "garmin_sync",
        TriggerKind::Interval,
        kw(json!({"hours": 6})),
        300,
        true,
        |_state, _run| async { Err("boom".to_string()) },
    );
    let _ = run_job_once(&state, "garmin_sync").await.expect("job tick");
    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    let failed = alerts
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:garmin_sync"))
        .expect("alert");
    let expected = vitals_core::i18n::t_lang(
        "ru",
        "alert.job_failed",
        &[
            ("job", "garmin_sync".to_string()),
            ("error", "boom".to_string()),
        ],
    );
    assert_eq!(failed.str("message").as_deref(), Some(expected.as_str()));
}

#[tokio::test]
async fn repeated_failures_do_not_pile_up() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, db) = test_state().await;
    register_job_fn(
        "hevy_sync",
        TriggerKind::Interval,
        kw(json!({"hours": 6})),
        300,
        true,
        |_state, _run| async { Err("still down".to_string()) },
    );

    for _ in 0..3 {
        let outcome = run_job_once(&state, "hevy_sync").await.expect("job tick");
        assert!(matches!(outcome, JobTickOutcome::Failed(_)));
    }

    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    let failed: Vec<_> = alerts
        .iter()
        .filter(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:hevy_sync"))
        .collect();
    assert_eq!(
        failed.len(),
        1,
        "the alert key must dedupe, not add a row per failed tick"
    );
}

#[tokio::test]
async fn successful_run_clears_the_alert() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, db) = test_state().await;
    let fail = Arc::new(AtomicBool::new(true));
    let flag = fail.clone();
    register_job_fn(
        "hevy_sync",
        TriggerKind::Interval,
        kw(json!({"hours": 6})),
        300,
        true,
        move |_state, _run| {
            let flag = flag.clone();
            async move {
                if flag.load(Ordering::SeqCst) {
                    Err("transient".to_string())
                } else {
                    Ok(())
                }
            }
        },
    );

    let first = run_job_once(&state, "hevy_sync").await.expect("job tick");
    assert!(matches!(first, JobTickOutcome::Failed(_)));
    {
        let mut conn = db.acquire().await.expect("conn");
        let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
            .await
            .expect("alerts");
        assert!(alerts
            .iter()
            .any(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:hevy_sync")));
    }

    fail.store(false, Ordering::SeqCst);
    let second = run_job_once(&state, "hevy_sync").await.expect("job tick");
    assert_eq!(second, JobTickOutcome::Ran);
    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    assert!(!alerts
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:hevy_sync")));
}

#[tokio::test]
async fn panicking_job_is_recorded_as_failed_and_raises_alert() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, db) = test_state().await;
    register_job_fn(
        "panicker",
        TriggerKind::Interval,
        kw(json!({"minutes": 5})),
        300,
        true,
        |_state, _run| async { panic!("boom inside job") },
    );

    let outcome = run_job_once(&state, "panicker")
        .await
        .expect("panic must be caught by the tick runner, not unwind the caller");
    match outcome {
        JobTickOutcome::Failed(detail) => {
            assert!(detail.contains("panicked"), "{detail}");
            assert!(detail.contains("boom inside job"), "{detail}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(
        scheduler_heartbeat_age(&state.redis, "panicker")
            .await
            .is_some(),
        "heartbeat was stamped after acquiring the lock and before the panic"
    );
    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    let alert = alerts
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:panicker"))
        .expect("fresh heartbeat must not mask the job_failed alert");
    assert!(alert
        .str("message")
        .unwrap_or_default()
        .contains("boom inside job"));
}

#[tokio::test]
async fn redis_lock_error_is_failed_not_lock_busy_and_keeps_failure_alert() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let db = Db::connect_memory().await.expect("memory db");
    migrate(&db).await.expect("migrate");
    let state = AppState::new(
        db.clone(),
        RedisHandle::unavailable(),
        CoreConfig::defaults(),
        web_config(),
    );
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    register_job_fn(
        "redis_locked",
        TriggerKind::Interval,
        kw(json!({"minutes": 5})),
        300,
        true,
        move |_state, _run| {
            let flag = flag.clone();
            async move {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            }
        },
    );
    // Seed a previous failure: the Redis error path must not resolve it.
    {
        let mut conn = db.acquire().await.expect("conn");
        alerts_service::raise_alert(
            &mut conn,
            Domain::System.as_str(),
            "warn",
            "old failure",
            "scheduler.job_failed:redis_locked",
            "",
            false,
        )
        .await
        .expect("seed alert");
        conn.commit().await.expect("commit");
    }

    let outcome = run_job_once(&state, "redis_locked").await.expect("tick");
    match outcome {
        JobTickOutcome::Failed(detail) => {
            assert!(detail.contains("scheduler lock error"), "{detail}");
            assert!(detail.contains("redis unavailable"), "{detail}");
        }
        other => panic!("expected Failed (not LockBusy), got {other:?}"),
    }
    assert!(!ran.load(Ordering::SeqCst));
    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    let alert = alerts
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:redis_locked"))
        .expect("job_failed alert must remain active on Redis lock error");
    assert!(alert
        .str("message")
        .unwrap_or_default()
        .contains("redis unavailable"));
}

#[tokio::test]
async fn late_misfire_uses_scheduled_local_date_not_wall_clock_date() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, _db) = test_state().await;
    let captured = Arc::new(Mutex::new(None));
    let sink = captured.clone();
    register_job_fn(
        "late_job",
        TriggerKind::Interval,
        kw(json!({"minutes": 5})),
        300,
        true,
        move |_state, run| {
            let sink = sink.clone();
            async move {
                *sink.lock().expect("capture") = Some(run);
                Ok(())
            }
        },
    );

    let today = vitals_core::timeutils::today_local();
    let scheduled_date = today - 1.day();
    let fire_local = scheduled_date.at(23, 59, 0, 0);
    let fire_utc = vitals_core::timeutils::local_naive_to_utc(fire_local);
    let timezone = state.config().timezone;
    let outcome = run_job_once_at(&state, "late_job", fire_utc, &timezone)
        .await
        .expect("tick");
    assert_eq!(outcome, JobTickOutcome::Ran);

    let run = captured.lock().expect("capture").expect("context passed");
    assert_eq!(run.fire_time, fire_utc);
    assert_eq!(run.local_date, scheduled_date);
    assert_ne!(
        run.local_date, today,
        "the logical date must be the scheduled day, not the new day after midnight"
    );
}

#[tokio::test]
async fn nutrition_day_end_after_midnight_closes_the_scheduled_day() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let env = clear_environment_jobs();
    let (state, db) = test_state().await;
    register_all_jobs(None);

    let today = vitals_core::timeutils::today_local();
    let scheduled_date = today - 1.day();
    {
        let mut conn = db.acquire().await.expect("conn");
        vitals_core::conflict_registrations::register_all_resolvers();
        vitals_core::conflict_catalog::sync_catalog(&mut conn)
            .await
            .expect("catalog");
        conn.execute(
            "INSERT INTO glp1_dose_phases (start_date, drug, dose_mg) VALUES (?, 'semaglutide', 1.0)",
            vitals_core::params![scheduled_date],
        )
        .await
        .expect("phase");
        vitals_fitness::nutrition_service::log_meal(
            &mut conn,
            &vitals_fitness::nutrition_service::NewMeal::new(scheduled_date, "Breakfast").macros(
                Some(300.0),
                Some(20.0),
                None,
                None,
            ),
        )
        .await
        .expect("meal");
        conn.commit().await.expect("commit");
    }

    let fire_local = scheduled_date.at(23, 0, 18, 0);
    let fire_utc = vitals_core::timeutils::local_naive_to_utc(fire_local);
    let timezone = state.config().timezone;
    let outcome = run_job_once_at(&state, "nutrition_day_end", fire_utc, &timezone)
        .await
        .expect("job");
    let _ = &env;
    assert_eq!(outcome, JobTickOutcome::Ran);

    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some("nutrition"))
        .await
        .expect("alerts");
    let expected_ref = format!("meal:{}", scheduled_date.strftime("%Y-%m-%d"));
    assert!(
        alerts
            .iter()
            .any(|a| a.opt_str("entity_ref").as_deref() == Some(expected_ref.as_str())),
        "day-end rule must evaluate the scheduled day's totals and reference {expected_ref}; alerts: {alerts:?}"
    );
}

// ── Keepalive / misfires / lock behavior ─────────────────────────────────────

#[tokio::test]
async fn keepalive_job_actually_records_its_heartbeat() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, _db) = test_state().await;
    let outcome = run_job_once(&state, KEEPALIVE_JOB_ID)
        .await
        .expect("keepalive");
    assert_eq!(outcome, JobTickOutcome::Ran);
    assert!(scheduler_heartbeat_age(&state.redis, KEEPALIVE_JOB_ID)
        .await
        .is_some());
}

#[tokio::test]
async fn jobs_tolerate_a_stalled_loop_instead_of_dropping_the_run() {
    let _test = test_lock().lock().await;
    const {
        assert!(JOB_DEFAULTS_MISFIRE_GRACE_TIME >= 3600);
    }
}

#[tokio::test]
async fn lock_busy_skips_the_job_without_stamping_heartbeat_or_clearing_alert() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let (state, db) = test_state().await;
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    register_job_fn(
        "garmin_sync",
        TriggerKind::Interval,
        kw(json!({"hours": 6})),
        300,
        true,
        move |_state, _run| {
            let flag = flag.clone();
            async move {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            }
        },
    );
    {
        let mut conn = db.acquire().await.expect("conn");
        alerts_service::raise_alert(
            &mut conn,
            Domain::System.as_str(),
            "warn",
            "previous failure",
            "scheduler.job_failed:garmin_sync",
            "",
            false,
        )
        .await
        .expect("seed alert");
        conn.commit().await.expect("commit");
    }

    let held = scheduler_lock(Some(&state.redis), "garmin_sync", 30).await;
    assert!(held.acquired());
    let outcome = run_job_once(&state, "garmin_sync").await.expect("tick");
    assert_eq!(outcome, JobTickOutcome::LockBusy);
    assert!(
        !ran.load(Ordering::SeqCst),
        "busy lock must skip the runner"
    );
    assert!(
        scheduler_heartbeat_age(&state.redis, "garmin_sync")
            .await
            .is_none(),
        "heartbeat must only be stamped after acquiring the lock"
    );
    {
        let mut conn = db.acquire().await.expect("conn");
        let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
            .await
            .expect("alerts");
        assert!(
            alerts
                .iter()
                .any(|a| a.str("alert_key").as_deref() == Some("scheduler.job_failed:garmin_sync")),
            "LockBusy must not resolve an active failure alert"
        );
    }

    held.release().await;
    let outcome = run_job_once(&state, "garmin_sync").await.expect("tick");
    assert_eq!(outcome, JobTickOutcome::Ran);
    assert!(ran.load(Ordering::SeqCst));
    assert!(
        scheduler_heartbeat_age(&state.redis, "garmin_sync")
            .await
            .is_some(),
        "heartbeat is stamped once the lock is acquired"
    );
}

#[tokio::test]
async fn scheduler_lock_releases_only_its_own_token() {
    let _test = test_lock().lock().await;
    let redis = RedisHandle::memory();
    let guard = scheduler_lock(Some(&redis), "garmin", 30).await;
    assert!(guard.acquired());
    let busy = scheduler_lock(Some(&redis), "garmin", 30).await;
    assert!(!busy.acquired());
    assert_eq!(
        with_scheduler_lock(Some(&redis), "garmin", 30, || async { 7 }).await,
        Ok(None)
    );

    // Simulate TTL expiry + a different worker acquiring the lock.
    assert!(redis.set("scheduler:lock:garmin", "other-token").await);
    guard.release().await;
    assert_eq!(
        redis.get("scheduler:lock:garmin").await.as_deref(),
        Some("other-token"),
        "compare-and-delete must not remove another owner's token"
    );

    assert_eq!(
        with_scheduler_lock(Some(&redis), "free_job", 30, || async { 7 }).await,
        Ok(Some(7))
    );
    assert!(redis.get("scheduler:lock:free_job").await.is_none());
}

#[tokio::test]
async fn heartbeat_age_and_seeding() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let redis = RedisHandle::memory();
    assert_eq!(scheduler_heartbeat_age(&redis, "missing").await, None);

    record_scheduler_heartbeat(&redis, "sample").await;
    let age = scheduler_heartbeat_age(&redis, "sample")
        .await
        .expect("heartbeat age");
    assert!((0.0..5.0).contains(&age));

    assert!(redis.set("scheduler:last_run:bad", "not-a-number").await);
    assert_eq!(scheduler_heartbeat_age(&redis, "bad").await, None);

    let future = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 3600;
    assert!(
        redis
            .set("scheduler:last_run:future", &future.to_string())
            .await
    );
    assert_eq!(scheduler_heartbeat_age(&redis, "future").await, Some(0.0));

    let _env = clear_environment_jobs();
    register_all_jobs(None);
    let ids = heartbeat_job_ids();
    assert_eq!(ids.first().map(String::as_str), Some(KEEPALIVE_JOB_ID));
    assert!(!ids.iter().any(|id| id == "garmin_pulse"));
    seed_heartbeats(&redis).await;
    for id in &ids {
        assert!(
            redis
                .get(&format!("scheduler:last_run:{id}"))
                .await
                .is_some(),
            "seed_heartbeats must stamp {id}"
        );
    }
    assert!(redis.get("scheduler:last_run:garmin_pulse").await.is_none());
}

// ── Registration & schedules ─────────────────────────────────────────────────

#[tokio::test]
async fn hevy_sync_runs_on_the_clock_not_off_boot() {
    let _test = test_lock().lock().await;
    let _env = clear_environment_jobs();
    register_all_jobs(None);
    let jobs = registry_map();
    let hevy = &jobs["hevy_sync"];
    let garmin = &jobs["garmin_sync"];
    assert_eq!(hevy.trigger, TriggerKind::Cron);
    assert_eq!(
        hevy.trigger_kwargs.get("hour").and_then(Value::as_str),
        Some("*/6")
    );
    assert_ne!(
        hevy.trigger_kwargs.get("minute"),
        garmin.trigger_kwargs.get("minute")
    );
}

#[tokio::test]
async fn register_all_jobs_default_schedules_match_python() {
    let _test = test_lock().lock().await;
    let _env = clear_environment_jobs();
    register_all_jobs(None);
    let jobs = registry_map();
    let ids: Vec<&str> = jobs.keys().map(String::as_str).collect();
    assert_eq!(
        ids,
        vec![
            "daily_brief",
            "evening_block",
            "garmin_pulse",
            "garmin_sync",
            "garmin_weight_export",
            "glp1_plateau",
            "hevy_sync",
            "hrt_reminders",
            "nudges",
            "nutrition_day_end",
            "plan_steps",
            "raw_payload_sweep",
            "share_purge",
            "skincare_evening",
            "skincare_morning",
        ]
    );

    let check_cron = |id: &str, kwargs: Value, lock_ttl: u64, heartbeat: bool| {
        let spec = &jobs[id];
        assert_eq!(spec.trigger, TriggerKind::Cron, "{id}");
        assert_eq!(spec.trigger_kwargs, kw(kwargs), "{id}");
        assert_eq!(spec.lock_ttl, lock_ttl, "{id}");
        assert_eq!(spec.heartbeat, heartbeat, "{id}");
    };

    check_cron("glp1_plateau", json!({"hour": 6, "minute": 0}), 300, true);
    check_cron("hrt_reminders", json!({"hour": 7, "minute": 0}), 300, true);
    check_cron(
        "nutrition_day_end",
        json!({"hour": 23, "minute": 0}),
        300,
        true,
    );
    check_cron(
        "raw_payload_sweep",
        json!({"hour": 3, "minute": 30}),
        300,
        true,
    );
    check_cron("share_purge", json!({"hour": 4, "minute": 0}), 300, true);
    check_cron("hevy_sync", json!({"hour": "*/6", "minute": 30}), 300, true);
    check_cron(
        "garmin_sync",
        json!({"hour": "*/6", "minute": 0}),
        vitals_garmin::garmin_service::PULL_LOCK_TTL,
        true,
    );
    check_cron(
        "daily_brief",
        json!({"hour": "11-16", "minute": 0}),
        900,
        true,
    );
    check_cron(
        "evening_block",
        json!({"hour": 23, "minute": 45}),
        300,
        true,
    );
    check_cron(
        "skincare_morning",
        json!({"hour": 10, "minute": 30}),
        300,
        true,
    );
    check_cron(
        "skincare_evening",
        json!({"hour": 22, "minute": 30}),
        300,
        true,
    );
    check_cron("nudges", json!({"minute": 5}), 300, true);
    check_cron("plan_steps", json!({"minute": "*/15"}), 300, true);

    let export = &jobs["garmin_weight_export"];
    assert_eq!(export.trigger, TriggerKind::Interval);
    assert_eq!(export.trigger_kwargs, kw(json!({"minutes": 15})));
    assert_eq!(export.lock_ttl, 900);
    assert!(export.heartbeat);

    let pulse = &jobs["garmin_pulse"];
    assert_eq!(pulse.trigger, TriggerKind::Interval);
    assert_eq!(pulse.trigger_kwargs, kw(json!({"seconds": 900})));
    assert_eq!(pulse.lock_ttl, vitals_garmin::garmin_service::PULL_LOCK_TTL);
    assert!(!pulse.heartbeat);

    assert!(!jobs.contains_key("weekly_digest"));
    for id in [
        "environment_poll",
        "environment_rollup",
        "environment_alerts",
        "environment_cubic",
    ] {
        assert!(!jobs.contains_key(id), "{id} needs env config");
    }

    let budgets = heartbeat_budgets("Europe/Chisinau");
    assert_eq!(budgets.get(KEEPALIVE_JOB_ID), Some(&120.0));
    assert!(!budgets.contains_key("garmin_pulse"));
    assert_eq!(
        budgets.get("garmin_sync"),
        Some(&(6.0 * 3600.0 + BUDGET_SLACK_SECONDS))
    );
    assert_eq!(
        budgets.get("hevy_sync"),
        Some(&(6.0 * 3600.0 + BUDGET_SLACK_SECONDS))
    );
    assert_eq!(
        budgets.get("garmin_weight_export"),
        Some(&(15.0 * 60.0 + BUDGET_SLACK_SECONDS))
    );
    assert_eq!(
        budgets.get("daily_brief"),
        Some(&(19.0 * 3600.0 + BUDGET_SLACK_SECONDS))
    );
    assert_eq!(
        budgets.get("nudges"),
        Some(&(3600.0 + BUDGET_SLACK_SECONDS))
    );
}

#[tokio::test]
async fn register_all_jobs_modified_prefs_match_python() {
    let _test = test_lock().lock().await;
    let _env = clear_environment_jobs();
    register_all_jobs(Some(&json!({
        "brief_time": "09:15",
        "evening_time": "22:05",
        "skincare_morning_time": "08:00",
        "skincare_evening_time": "21:30",
        "garmin_sync_hours": 8,
        "garmin_weight_export_minutes": 30,
        "pulse_seconds": 0,
        "weekly_digest_enabled": true,
    })));
    let jobs = registry_map();

    assert!(!jobs.contains_key("garmin_pulse"));
    let brief = &jobs["daily_brief"];
    assert_eq!(brief.trigger, TriggerKind::Cron);
    assert_eq!(
        brief.trigger_kwargs,
        kw(json!({"hour": "9-14", "minute": 15}))
    );
    assert_eq!(brief.lock_ttl, 900);

    assert_eq!(
        jobs["evening_block"].trigger_kwargs,
        kw(json!({"hour": 22, "minute": 5}))
    );
    assert_eq!(
        jobs["skincare_morning"].trigger_kwargs,
        kw(json!({"hour": 8, "minute": 0}))
    );
    assert_eq!(
        jobs["skincare_evening"].trigger_kwargs,
        kw(json!({"hour": 21, "minute": 30}))
    );
    assert_eq!(
        jobs["garmin_sync"].trigger_kwargs,
        kw(json!({"hour": "*/8", "minute": 0}))
    );
    assert_eq!(
        jobs["garmin_weight_export"].trigger_kwargs,
        kw(json!({"minutes": 30}))
    );

    let digest = &jobs["weekly_digest"];
    assert_eq!(digest.trigger, TriggerKind::Cron);
    assert_eq!(
        digest.trigger_kwargs,
        kw(json!({"day_of_week": "mon", "hour": 8, "minute": 0}))
    );
    assert_eq!(digest.lock_ttl, 300);
    assert!(digest.heartbeat);

    // Turning the pulse back on registers it with the configured interval.
    register_all_jobs(Some(&json!({"pulse_seconds": 1800})));
    let jobs = registry_map();
    let pulse = &jobs["garmin_pulse"];
    assert_eq!(pulse.trigger, TriggerKind::Interval);
    assert_eq!(pulse.trigger_kwargs, kw(json!({"seconds": 1800})));
    assert_eq!(pulse.lock_ttl, vitals_garmin::garmin_service::PULL_LOCK_TTL);
    assert!(!pulse.heartbeat);
    // weekly digest default off again on this second rebuild
    assert!(!jobs.contains_key("weekly_digest"));
}

#[tokio::test]
async fn register_all_jobs_clamps_sync_hours_and_parses_bool_strings() {
    let _test = test_lock().lock().await;
    let _env = clear_environment_jobs();
    register_all_jobs(Some(&json!({
        "garmin_sync_hours": 0,
        "weekly_digest_enabled": "false",
    })));
    let jobs = registry_map();
    assert_eq!(
        jobs["garmin_sync"].trigger_kwargs,
        kw(json!({"hour": "*/1", "minute": 0}))
    );
    assert!(
        !jobs.contains_key("weekly_digest"),
        "string \"false\" must disable weekly_digest"
    );

    register_all_jobs(Some(&json!({
        "garmin_sync_hours": 99,
        "weekly_digest_enabled": "true",
    })));
    let jobs = registry_map();
    assert_eq!(
        jobs["garmin_sync"].trigger_kwargs,
        kw(json!({"hour": "*/23", "minute": 0}))
    );
    assert!(jobs.contains_key("weekly_digest"));
}

// ── Environment jobs ─────────────────────────────────────────────────────────

#[tokio::test]
async fn no_station_address_means_no_environment_jobs() {
    let _test = test_lock().lock().await;
    let _env = clear_environment_jobs();
    register_all_jobs(None);
    let jobs = registry_map();
    for id in [
        "environment_poll",
        "environment_rollup",
        "environment_alerts",
        "environment_cubic",
    ] {
        assert!(!jobs.contains_key(id), "{id}");
    }
}

#[tokio::test]
async fn a_station_registers_the_poll_and_the_rollup() {
    let _test = test_lock().lock().await;
    let _env = EnvGuard::set(&[
        ("VITALS_ENV_STATION_URL", "http://station.test"),
        ("VITALS_ENV_POLL_SECONDS", ""),
        ("VITALS_ENV_CUBIC_URL", ""),
        ("VITALS_CUBIC_URL", ""),
    ]);
    register_all_jobs(None);
    let jobs = registry_map();
    let poll = &jobs["environment_poll"];
    let rollup = &jobs["environment_rollup"];
    let alerts = &jobs["environment_alerts"];
    assert_eq!(poll.trigger, TriggerKind::Interval);
    assert_eq!(poll.trigger_kwargs, kw(json!({"seconds": 10})));
    assert_eq!(rollup.trigger, TriggerKind::Interval);
    assert_eq!(rollup.trigger_kwargs, kw(json!({"minutes": 5})));
    assert_eq!(alerts.trigger, TriggerKind::Interval);
    assert_eq!(alerts.trigger_kwargs, kw(json!({"seconds": 30})));
    // The lock outlives one poll and a stuck one cannot pile up behind itself.
    assert!(poll.lock_ttl > 8 && poll.lock_ttl <= 60);
    assert_eq!(poll.lock_ttl, 30);
    assert_eq!(rollup.lock_ttl, 240);
    assert_eq!(alerts.lock_ttl, 60);
    assert!(poll.heartbeat && rollup.heartbeat && alerts.heartbeat);
    assert!(!jobs.contains_key("environment_cubic"));
}

#[tokio::test]
async fn the_poll_interval_is_bounded() {
    let _test = test_lock().lock().await;
    for (raw, seconds) in [
        ("5", 5),
        ("30", 30),
        ("60", 60),
        ("1", 5),
        ("999", 60),
        ("abc", 10),
        ("", 10),
    ] {
        let _env = EnvGuard::set(&[
            ("VITALS_ENV_STATION_URL", "http://station.test"),
            ("VITALS_ENV_POLL_SECONDS", raw),
            ("VITALS_ENV_CUBIC_URL", ""),
            ("VITALS_CUBIC_URL", ""),
        ]);
        register_all_jobs(None);
        assert_eq!(
            registry_map()["environment_poll"].trigger_kwargs,
            kw(json!({"seconds": seconds})),
            "raw poll seconds {raw:?}"
        );
    }
}

#[tokio::test]
async fn the_station_settings_come_from_the_environment() {
    let _test = test_lock().lock().await;
    let _env = EnvGuard::set(&[
        ("VITALS_ENV_STATION_URL", " http://station.test:8080 "),
        ("VITALS_ENV_STATION_USER", "u"),
        ("VITALS_ENV_STATION_PASSWORD", "p"),
        ("VITALS_ENV_STATION_ID", "study"),
        ("VITALS_ENV_POLL_SECONDS", ""),
        ("VITALS_ENV_CUBIC_URL", ""),
        ("VITALS_CUBIC_URL", ""),
    ]);
    assert_eq!(
        vitals_scheduler::jobs::env_station_url(),
        "http://station.test:8080"
    );
    assert_eq!(vitals_scheduler::jobs::env_poll_seconds(), 10);
    assert_eq!(vitals_environment::config::station_id(), "study");
    register_all_jobs(None);
    assert!(registry_map().contains_key("environment_poll"));
}

#[tokio::test]
async fn environment_cubic_registration_and_interval_bounds() {
    let _test = test_lock().lock().await;
    let _env = EnvGuard::set(&[
        ("VITALS_ENV_STATION_URL", ""),
        ("VITALS_ENV_CUBIC_URL", "http://cubic.test"),
        ("VITALS_CUBIC_URL", ""),
        ("VITALS_ENV_CUBIC_INTERVAL_SECONDS", ""),
    ]);
    register_all_jobs(None);
    let cubic = &registry_map()["environment_cubic"];
    assert_eq!(cubic.trigger, TriggerKind::Interval);
    assert_eq!(cubic.trigger_kwargs, kw(json!({"seconds": 30})));
    assert_eq!(cubic.lock_ttl, 60);
    assert!(cubic.heartbeat);

    for (raw, seconds) in [("5", 10), ("10", 10), ("120", 120), ("999", 300), ("x", 30)] {
        let _env = EnvGuard::set(&[
            ("VITALS_ENV_STATION_URL", ""),
            ("VITALS_ENV_CUBIC_URL", "http://cubic.test"),
            ("VITALS_CUBIC_URL", ""),
            ("VITALS_ENV_CUBIC_INTERVAL_SECONDS", raw),
        ]);
        register_all_jobs(None);
        assert_eq!(
            registry_map()["environment_cubic"].trigger_kwargs,
            kw(json!({"seconds": seconds})),
            "raw cubic seconds {raw:?}"
        );
    }
}

// ── Budgets ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn budget_matches_each_job_schedule() {
    let _test = test_lock().lock().await;
    clear_jobs();
    register_noop("hevy_sync", TriggerKind::Interval, kw(json!({"hours": 6})));
    register_noop(
        "garmin_sync",
        TriggerKind::Cron,
        kw(json!({"hour": "3,11,16,22", "minute": 0})),
    );
    register_noop(
        "weekly_digest",
        TriggerKind::Cron,
        kw(json!({"day_of_week": "mon", "hour": 8})),
    );

    let budgets = heartbeat_budgets("Europe/Chisinau");
    let slack = BUDGET_SLACK_SECONDS;

    assert_eq!(budgets[KEEPALIVE_JOB_ID], 120.0);
    assert_eq!(budgets["hevy_sync"], 6.0 * 3600.0 + slack);
    assert_eq!(budgets["garmin_sync"], 8.0 * 3600.0 + slack);
    assert!(
        (budgets["weekly_digest"] - (7.0 * 86400.0 + slack)).abs() <= 3600.0,
        "weekly budget {}",
        budgets["weekly_digest"]
    );
}

// ── Engine start / dynamic reload ────────────────────────────────────────────

#[tokio::test]
async fn start_registers_jobs_seeds_heartbeats_and_reloads_prefs() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let _env = clear_environment_jobs();
    let (state, _db) = test_state().await;

    let handle = vitals_scheduler::start(state.clone())
        .await
        .expect("scheduler start");
    let jobs = registry_map();
    assert!(jobs.contains_key("garmin_pulse"));
    assert!(!jobs.contains_key("weekly_digest"));
    for id in heartbeat_job_ids() {
        assert!(
            scheduler_heartbeat_age(&state.redis, &id).await.is_some(),
            "start seeds heartbeat for {id}"
        );
    }

    {
        let mut conn = state.db.acquire().await.expect("conn");
        prefs::set_prefs(
            &mut conn,
            &json!({
                "brief_time": "08:00",
                "pulse_seconds": 0,
                "weekly_digest_enabled": true,
            }),
        )
        .await
        .expect("set prefs");
        conn.commit().await.expect("commit prefs");
    }

    handle.reload().await.expect("reload scheduler");
    let jobs = registry_map();
    assert!(
        !jobs.contains_key("garmin_pulse"),
        "pulse removed on reload"
    );
    assert!(jobs.contains_key("weekly_digest"), "digest added on reload");
    assert_eq!(
        jobs["daily_brief"].trigger_kwargs,
        kw(json!({"hour": "8-13", "minute": 0}))
    );
    assert!(
        scheduler_heartbeat_age(&state.redis, "weekly_digest")
            .await
            .is_some(),
        "reload seeds newly registered heartbeat"
    );
    drop(handle);
}

// ── Built-in adapter smoke tests ─────────────────────────────────────────────

#[tokio::test]
async fn wired_builtin_jobs_run_on_an_empty_db() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let _env = clear_environment_jobs();
    let (state, db) = test_state().await;
    register_all_jobs(None);

    for job_id in [
        "glp1_plateau",
        "hrt_reminders",
        "nutrition_day_end",
        "raw_payload_sweep",
        "share_purge",
        "hevy_sync",
        "garmin_sync",
        "garmin_weight_export",
        "garmin_pulse",
        "skincare_morning",
        "skincare_evening",
        "nudges",
        "plan_steps",
    ] {
        let outcome = run_job_once(&state, job_id).await.expect("job tick");
        assert_eq!(outcome, JobTickOutcome::Ran, "{job_id}");
    }

    let mut conn = db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some(Domain::System.as_str()))
        .await
        .expect("alerts");
    assert!(
        alerts.iter().all(|a| !a
            .str("alert_key")
            .unwrap_or_default()
            .starts_with("scheduler.job_failed:")),
        "no builtin job failed: {alerts:?}"
    );
}

#[tokio::test]
async fn share_purge_clears_only_expired_snapshots() {
    let _test = test_lock().lock().await;
    clear_jobs();
    let _env = clear_environment_jobs();
    let (state, db) = test_state().await;
    register_all_jobs(None);

    let mut conn = db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let now = vitals_core::timeutils::now_local();
    let past = now - 2.days();
    let future = now + 2.days();
    for (token, expires_at, snapshot) in [
        ("expired", past, Some(serde_json::json!({"ok": true}))),
        ("active", future, Some(serde_json::json!({"ok": true}))),
    ] {
        conn.insert(
            "INSERT INTO shared_reports \
             (token, password_hash, title, domains, period_start, period_end, snapshot, expires_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vitals_core::params![
                token,
                "$2b$04$abcdefghijklmnopqrstuuuuuuuuuuuuuuuuuuuuuuuuuuuuuuu",
                "Report",
                serde_json::json!(["weight"]),
                date(2026, 1, 1),
                date(2026, 1, 7),
                vitals_core::db::SqlVal::json_opt(snapshot),
                expires_at,
                now,
                now,
            ],
        )
        .await
        .expect("insert share");
    }
    conn.commit().await.expect("commit");
    drop(conn);

    let outcome = run_job_once(&state, "share_purge")
        .await
        .expect("share_purge");
    assert_eq!(outcome, JobTickOutcome::Ran);

    let mut conn = db.acquire().await.expect("conn");
    let expired = conn
        .query_one(
            "SELECT snapshot FROM shared_reports WHERE token = ?",
            vitals_core::params!["expired"],
        )
        .await
        .expect("query");
    assert!(expired
        .as_ref()
        .and_then(|row| row.opt_json("snapshot"))
        .is_none());
    let active = conn
        .query_one(
            "SELECT snapshot FROM shared_reports WHERE token = ?",
            vitals_core::params!["active"],
        )
        .await
        .expect("query");
    assert!(active
        .as_ref()
        .and_then(|row| row.opt_json("snapshot"))
        .is_some());
}
