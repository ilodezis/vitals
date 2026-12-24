//! Integration tests for the MCP `get_settings`, `update_settings` and
//! `update_user_profile` tools.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::now_local;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle, SchedulerReload};
use vitals_settings::modules_service;

const ENV_KEYS: &[&str] = &[
    "VITALS_ENV_FILE",
    "VITALS_HEIGHT_CM",
    "VITALS_NUTRITION_CALORIES_MIN",
    "VITALS_NUTRITION_CALORIES_MAX",
];

fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
    dir: PathBuf,
    path: PathBuf,
}

impl EnvGuard {
    fn new(contents: &str) -> Self {
        let saved = ENV_KEYS
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();
        for k in ENV_KEYS {
            std::env::remove_var(k);
        }
        let dir =
            std::env::temp_dir().join(format!("vitals-settings-mcp-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(".env");
        std::fs::write(&path, contents).expect("write env");
        std::env::set_var("VITALS_ENV_FILE", &path);
        Self { saved, dir, path }
    }

    fn contents(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap_or_default()
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn test_state() -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    if let Ok(mut conn) = db.acquire().await {
        let _ = conn.begin().await;
        let _ = conn
            .execute(
                "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec![
                    "ui_language".into(),
                    SqlVal::Json(json!("ru")),
                ],
            )
            .await;
        let all_on = Value::Object(
            modules_service::MODULE_REGISTRY
                .iter()
                .map(|spec| (spec.key.to_string(), Value::Bool(true)))
                .collect(),
        );
        let _ = conn
            .execute(
                "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec!["enabled_modules".into(), SqlVal::Json(all_on)],
            )
            .await;
        let _ = conn.commit().await;
    }
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    let web = WebConfig {
        session_secret: "test-session-secret".to_string(),
        auth_username: "tester".to_string(),
        auth_password_hash: String::new(),
        session_ttl: 30 * 24 * 3600,
        cookie_secure: false,
        cookie_samesite: "lax".to_string(),
        mcp_client_id: "vitals-claude-connector".to_string(),
        mcp_client_secret: "test-mcp-secret".to_string(),
        mcp_redirect_hosts: vec!["claude.ai".to_string()],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn setup(content: &str) -> (EnvGuard, Arc<AppState>) {
    let env = EnvGuard::new(content);
    vitals_core::runtime_settings::clear();
    let state = test_state().await;
    (env, state)
}

struct FakeScheduler(Arc<AtomicUsize>);

impl SchedulerReload for FakeScheduler {
    fn reload<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    match dispatch(name, args, state).await {
        ToolOutcome::Value(v) => v,
        other => panic!("expected value outcome, got {other:?}"),
    }
}

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("module");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn settings_sections_and_route_errors() {
    let _lock = env_lock().lock().await;
    let (_env, state) = setup("").await;

    let all = call(&state, "get_settings", json!({})).await;
    assert_eq!(all["profile"]["height_cm"], 190.0);
    assert_eq!(all["profile"]["sex"], "male");
    assert_eq!(all["profile"]["age"], 18);
    assert_eq!(all["profile"]["timezone"], "Europe/Chisinau");
    assert_eq!(
        all["profile"]["goals"],
        json!(["снижение жира", "сохранение мышц"])
    );
    assert_eq!(
        all["profile"]["nutrition_goals"],
        json!({"protein_target_g": 150.0, "calories_min": 1300, "calories_max": 1700})
    );
    assert_eq!(all["modules"]["enabled"]["weight"], true);
    assert_eq!(all["modules"]["enabled"]["nutrition"], true);
    assert_eq!(
        all["modules"]["core"],
        json!(["charts", "garmin", "labs", "reports", "weight"])
    );
    let optional = all["modules"]["optional"].as_array().unwrap();
    assert!(optional.iter().any(|v| v == "nutrition"));
    assert_eq!(optional.len(), 12);

    let profile = call(&state, "get_settings", json!({"section": "profile"})).await;
    assert_eq!(profile["height_cm"], 190.0);
    assert!(profile.get("pending_restart").is_none());
    let modules = call(&state, "get_settings", json!({"section": "modules"})).await;
    assert_eq!(modules["enabled"]["weight"], true);

    assert_eq!(
        call(&state, "get_settings", json!({"section": "nope"})).await,
        json!({"error": "unknown section 'nope' — use one of: all, profile, modules, proactive, environment"})
    );
    assert_eq!(
        call(
            &state,
            "get_settings",
            json!({"section": "all", "limit": 5})
        )
        .await,
        json!({"error": "get_settings(section='all') does not take: limit"})
    );
    assert_eq!(
        call(
            &state,
            "get_settings",
            json!({"section": "profile", "limit": 5})
        )
        .await,
        json!({"error": "get_settings(section='profile') does not take: limit"})
    );
    assert_eq!(
        call(
            &state,
            "get_settings",
            json!({"section": "modules", "limit": 5})
        )
        .await,
        json!({"error": "get_settings(section='modules') does not take: limit"})
    );
    assert_eq!(
        call(&state, "update_settings", json!({"section": "nope"})).await,
        json!({"error": "unknown section 'nope' — use one of: modules, conflict_rule, proactive, week_template, environment"})
    );

    let proactive = call(&state, "get_settings", json!({"section": "proactive"})).await;
    assert_eq!(proactive["enabled"], true);
    assert_eq!(proactive["prefs"]["brief_time"], "11:00");
    assert_eq!(proactive["week_template"]["mon"]["where"], "office");
    assert_eq!(proactive["week_template"]["sun"]["where"], "off");
    assert_eq!(proactive["recent_notifications"], json!([]));

    let env = call(&state, "get_settings", json!({"section": "environment"})).await;
    assert_eq!(env["co2_bad"], 1400);
    assert_eq!(
        env["night_window"],
        json!({"start": "00:00", "end": "12:00"})
    );
    assert_eq!(
        call(
            &state,
            "get_settings",
            json!({"section": "environment", "limit": 1})
        )
        .await,
        json!({"error": "get_settings(section='environment') does not take: limit"})
    );
}

#[tokio::test]
async fn profile_tool_updates_live_and_validates() {
    let _lock = env_lock().lock().await;
    let (env, state) = setup(
        "VITALS_HEIGHT_CM=190\nVITALS_NUTRITION_CALORIES_MIN=1300\nVITALS_NUTRITION_CALORIES_MAX=1700\n",
    )
    .await;
    let reloads = Arc::new(AtomicUsize::new(0));
    state
        .set_scheduler(Arc::new(FakeScheduler(reloads.clone())))
        .await;

    let updated = call(
        &state,
        "update_user_profile",
        json!({
            "height_cm": 175.0,
            "sex": "male",
            "age": 29,
            "timezone": "Europe/Berlin",
            "program": "Cut",
            "goals": ["fat loss", "muscle"],
            "protein_target_g": 185.0,
            "calories_min": 1800,
            "calories_max": 2200,
        }),
    )
    .await;
    assert!(updated.get("pending_restart").is_none());
    assert_eq!(updated["height_cm"], 175.0);
    assert_eq!(updated["age"], 29);
    assert_eq!(updated["sex"], "male");
    assert_eq!(updated["timezone"], "Europe/Berlin");
    assert_eq!(updated["program"], "Cut");
    assert_eq!(updated["goals"], json!(["fat loss", "muscle"]));
    assert_eq!(
        updated["nutrition_goals"],
        json!({"protein_target_g": 185.0, "calories_min": 1800, "calories_max": 2200})
    );
    assert_eq!(updated["goals"], json!(["fat loss", "muscle"]));
    assert!(reloads.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_HEIGHT_CM").as_deref(),
        Some("175")
    );
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_NUTRITION_CALORIES_MAX").as_deref(),
        Some("2200")
    );
    let before = env.contents();
    assert!(before.contains("VITALS_HEIGHT_CM=190"));

    let prof = call(&state, "get_settings", json!({"section": "profile"})).await;
    assert_eq!(prof["height_cm"], 175.0);
    assert_eq!(prof["goals"], json!(["fat loss", "muscle"]));
    assert!(prof.get("pending_restart").is_none());

    for (kwargs, needle) in [
        (json!({"height_cm": 30}), "height_cm"),
        (json!({"sex": "other"}), "sex"),
        (json!({"timezone": "Mars/Olympus"}), "timezone"),
        (json!({"goals": ["a, b"]}), "comma"),
        (json!({"calories_min": 2500}), "calories_min"),
        (json!({}), "nothing to change"),
    ] {
        let result = call(&state, "update_user_profile", kwargs).await;
        assert!(
            result["error"].as_str().unwrap_or("").contains(needle),
            "expected {needle} in {result}"
        );
        assert_eq!(env.contents(), before);
    }
    let prof_now = call(&state, "get_settings", json!({"section": "profile"})).await;
    assert_eq!(prof_now["height_cm"], 175.0);
    assert_eq!(prof_now["sex"], "male");
}

#[tokio::test]
async fn update_settings_modules_and_conflict_rule() {
    let _lock = env_lock().lock().await;
    let (_env, state) = setup("").await;

    assert_eq!(
        call(&state, "update_settings", json!({"section": "modules"})).await,
        json!({"error": "update_settings(section='modules') needs: enabled, key"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "modules", "key": "genetics", "enabled": false, "rule_id": 1})
        )
        .await,
        json!({"error": "update_settings(section='modules') does not take: rule_id"})
    );
    let off = call(
        &state,
        "update_settings",
        json!({"section": "modules", "key": "genetics", "enabled": false}),
    )
    .await;
    assert_eq!(off["module"], "genetics");
    assert_eq!(off["status"], "disabled");
    assert_eq!(off["enabled"]["genetics"], false);
    assert_eq!(
        off["note"],
        "Module 'genetics' disabled. Its data (genetic traits, SNP markers, and carrier status) is hidden from today, snapshot, and navigation."
    );
    let on = call(
        &state,
        "update_settings",
        json!({"section": "modules", "key": "genetics", "enabled": true}),
    )
    .await;
    assert_eq!(on["enabled"]["genetics"], true);
    assert_eq!(on["status"], "enabled");
    assert!(on["note"].as_str().unwrap().contains("now visible in"));
    let core = call(
        &state,
        "update_settings",
        json!({"section": "modules", "key": "weight", "enabled": false}),
    )
    .await;
    assert_eq!(
        core,
        json!({"error": "module 'weight' is core and cannot be disabled"})
    );
    let unknown = call(
        &state,
        "update_settings",
        json!({"section": "modules", "key": "today", "enabled": false}),
    )
    .await;
    assert_eq!(unknown, json!({"error": "unknown module 'today'"}));

    // conflict_rule
    let rule_id = {
        let mut conn = state.db.acquire().await.unwrap();
        conn.begin().await.unwrap();
        let now = now_local();
        let id = conn
            .insert(
                "INSERT INTO conflict_rules (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, category, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                vec![
                    "hard_block".into(),
                    "skincare".into(),
                    SqlVal::Json(json!({"retinoid": true})),
                    "skincare".into(),
                    SqlVal::Json(json!({"peel": true})),
                    "block".into(),
                    "retinoid + peel".into(),
                    "dermatology".into(),
                    true.into(),
                    now.into(),
                    now.into(),
                ],
            )
            .await
            .unwrap();
        conn.commit().await.unwrap();
        id
    };
    let toggled = call(
        &state,
        "update_settings",
        json!({"section": "conflict_rule", "rule_id": rule_id, "active": false}),
    )
    .await;
    assert_eq!(toggled["id"], rule_id);
    assert_eq!(toggled["active"], false);
    assert_eq!(toggled["condition_a"], json!({"retinoid": true}));
    let not_found = call(
        &state,
        "update_settings",
        json!({"section": "conflict_rule", "rule_id": 99999, "enabled": true}),
    )
    .await;
    assert_eq!(not_found, json!({"error": "Conflict rule 99999 not found"}));
    let both = call(
        &state,
        "update_settings",
        json!({"section": "conflict_rule", "rule_id": rule_id, "active": true, "enabled": true}),
    )
    .await;
    assert_eq!(
        both,
        json!({"error": "update_settings(section='conflict_rule') does not take: enabled"})
    );

    set_module(&state, "interactions", false).await;
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "conflict_rule", "rule_id": rule_id, "active": true})
        )
        .await,
        json!({"error": "module 'interactions' is disabled"})
    );
}

#[tokio::test]
async fn update_settings_proactive_week_template_and_environment() {
    let _lock = env_lock().lock().await;
    let (_env, state) = setup("").await;
    let reloads = Arc::new(AtomicUsize::new(0));
    state
        .set_scheduler(Arc::new(FakeScheduler(reloads.clone())))
        .await;

    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "proactive", "values": {"brief_time": "08:30"}})
        )
        .await,
        json!({
            "prefs": {
                "brief_time": "08:30",
                "evening_time": "23:45",
                "skincare_morning_time": "10:30",
                "skincare_evening_time": "22:30",
                "day_end": "05:00",
                "quiet_start": "02:00",
                "quiet_end": "10:00",
                "daily_budget": 4,
                "garmin_sync_hours": 6,
                "garmin_weight_export_minutes": 15,
                "garmin_weight_max_age_days": 30,
                "pulse_seconds": 900,
                "pulse_start_hour": 8,
                "pulse_end_hour": 24,
                "nudges": {
                    "activity": true,
                    "nutrition": true,
                    "data": true,
                    "environment": true,
                    "skincare": true
                },
                "weekly_digest_enabled": false,
                "bot_enabled": true
            },
            "adjusted": false
        })
    );
    assert!(reloads.load(Ordering::SeqCst) >= 1);

    let clamped = call(
        &state,
        "update_settings",
        json!({"section": "proactive", "values": {"daily_budget": 50}}),
    )
    .await;
    assert_eq!(clamped["prefs"]["daily_budget"], 12);
    assert_eq!(clamped["adjusted"], true);

    let nudges = call(
        &state,
        "update_settings",
        json!({"section": "proactive", "values": {"nudges": {"activity": false}}}),
    )
    .await;
    assert_eq!(nudges["prefs"]["nudges"]["activity"], false);
    assert_eq!(nudges["prefs"]["nudges"]["skincare"], true);
    assert_eq!(nudges["adjusted"], false);

    let bad_nudges = call(
        &state,
        "update_settings",
        json!({"section": "proactive", "values": {"nudges": {"spam": true}}}),
    )
    .await;
    assert!(bad_nudges["error"]
        .as_str()
        .unwrap()
        .contains("unknown nudge categories ['spam']"));

    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "proactive", "values": {}})
        )
        .await,
        json!({"error": "nothing to change — pass at least one field"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "proactive", "values": {"bogus": 1}})
        )
        .await,
        json!({"error": "update_settings(section='proactive') does not take: bogus"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "proactive", "key": "x", "values": {"brief_time": "09:00"}})
        )
        .await,
        json!({"error": "update_settings(section='proactive') does not take: key"})
    );
    assert_eq!(
        call(&state, "update_settings", json!({"section": "proactive"})).await,
        json!({"error": "update_settings(section='proactive') needs: values (dict of changed fields)"})
    );

    // week_template
    let template = call(
        &state,
        "update_settings",
        json!({"section": "week_template", "values": {"tue": {"where": "remote", "gym": true}}}),
    )
    .await;
    assert_eq!(template["tue"]["where"], "remote");
    assert_eq!(template["tue"]["gym"], true);
    assert_eq!(template["mon"]["where"], "office");
    assert_eq!(template["mon"]["gym"], false);
    let merged = call(
        &state,
        "update_settings",
        json!({"section": "week_template", "values": {"tue": {"where": "office"}}}),
    )
    .await;
    assert_eq!(merged["tue"]["where"], "office");
    assert_eq!(merged["tue"]["gym"], true);
    let unknown_day = call(
        &state,
        "update_settings",
        json!({"section": "week_template", "values": {"foo": {"where": "office"}}}),
    )
    .await;
    assert_eq!(
        unknown_day,
        json!({"error": "unknown weekday(s) ['foo'] — use mon/tue/wed/thu/fri/sat/sun"})
    );
    let bad_day = call(
        &state,
        "update_settings",
        json!({"section": "week_template", "values": {"mon": "x"}}),
    )
    .await;
    assert_eq!(
        bad_day,
        json!({"error": "mon must be a dict of answers, got 'x'"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "week_template", "values": {}})
        )
        .await,
        json!({"error": "template must be a dict of weekday → answers (mon/tue/wed/thu/fri/sat/sun)"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "week_template"})
        )
        .await,
        json!({"error": "update_settings(section='week_template') needs: values"})
    );

    set_module(&state, "signals", false).await;
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "week_template", "values": {"mon": {"where": "office"}}})
        )
        .await,
        json!({"error": "module 'signals' is disabled"})
    );
    set_module(&state, "signals", true).await;

    // environment
    let saved = call(
        &state,
        "update_settings",
        json!({"section": "environment", "values": {"co2_warn": 1100, "night_start": "23:00"}}),
    )
    .await;
    assert_eq!(saved["co2_warn"], 1100);
    assert_eq!(saved["night_window"]["start"], "23:00");
    assert_eq!(saved["night_window"]["end"], "12:00");
    let got = call(&state, "get_settings", json!({"section": "environment"})).await;
    assert_eq!(got["co2_warn"], 1100);
    let fixed = call(
        &state,
        "update_settings",
        json!({"section": "environment", "values": {"co2_bad": 500}}),
    )
    .await;
    assert!(fixed["co2_bad"].as_i64().unwrap() > fixed["co2_warn"].as_i64().unwrap());
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "environment", "values": {}})
        )
        .await,
        json!({"error": "nothing to change — pass at least one field"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "environment", "values": {"bogus": 1}})
        )
        .await,
        json!({"error": "update_settings(section='environment') does not take: bogus"})
    );
    assert_eq!(
        call(&state, "update_settings", json!({"section": "environment"})).await,
        json!({"error": "update_settings(section='environment') needs: values (dict of changed fields)"})
    );

    set_module(&state, "environment", false).await;
    assert_eq!(
        call(&state, "get_settings", json!({"section": "environment"})).await,
        json!({"error": "module 'environment' is disabled"})
    );
    assert_eq!(
        call(
            &state,
            "update_settings",
            json!({"section": "environment", "values": {"co2_warn": 1200}})
        )
        .await,
        json!({"error": "module 'environment' is disabled"})
    );
}

fn assert_db_tool_error(outcome: ToolOutcome, context: &str) {
    match outcome {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(!validation, "{context}: expected non-validation error");
            assert!(
                !message.contains("no such table")
                    && !message.contains("app_settings")
                    && !message.contains("pool closed")
                    && !message.contains("sqlite"),
                "{context}: raw DB error leaked: {message}"
            );
        }
        other => panic!("{context}: expected ToolOutcome::Error, got {other:?}"),
    }
}

#[tokio::test]
async fn settings_profile_and_resource_db_errors_surface_as_errors() {
    let _lock = env_lock().lock().await;
    let (_env, state) = setup("VITALS_HEIGHT_CM=190\n").await;

    // Validation / core-module errors stay ToolOutcome::Value (isError: false).
    let locked = call(
        &state,
        "update_settings",
        json!({"section": "modules", "key": "weight", "enabled": false}),
    )
    .await;
    assert!(locked["error"].as_str().unwrap_or("").contains("core"));

    // Prime Redis cache so module_enabled("signals") still succeeds before
    // set_week_template hits the missing app_settings table.
    set_module(&state, "signals", true).await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.execute("DROP TABLE app_settings", vec![])
            .await
            .expect("drop app_settings");
        conn.commit().await.expect("commit drop");
    }

    assert_db_tool_error(
        dispatch("get_settings", json!({"section": "all"}), &state).await,
        "get_settings(all)",
    );
    assert_db_tool_error(
        dispatch("get_settings", json!({"section": "profile"}), &state).await,
        "get_settings(profile)",
    );
    assert_db_tool_error(
        dispatch(
            "update_settings",
            json!({"section": "modules", "key": "glp1", "enabled": true}),
            &state,
        )
        .await,
        "update_settings(modules)",
    );
    assert_db_tool_error(
        dispatch(
            "update_settings",
            json!({"section": "proactive", "values": {"brief_time": "08:00"}}),
            &state,
        )
        .await,
        "update_settings(proactive)",
    );
    assert_db_tool_error(
        dispatch(
            "update_settings",
            json!({"section": "week_template", "values": {"mon": {"where": "office"}}}),
            &state,
        )
        .await,
        "update_settings(week_template)",
    );
    let res_err = vitals_mcp::tools::read_resource("vitals://profile", &state)
        .await
        .expect_err("vitals://profile must fail on DB error");
    assert!(
        !res_err.contains("no such table") && !res_err.contains("app_settings"),
        "raw DB error leaked from vitals://profile: {res_err}"
    );

    // Closed pool also makes get_settings(modules) fail as ToolOutcome::Error.
    state.db.close().await;
    assert_db_tool_error(
        dispatch("get_settings", json!({"section": "modules"}), &state).await,
        "get_settings(modules)",
    );
}
