//! Integration tests for the MCP `signals`, `environment` and `alerts` tools.

use jiff::civil::Date;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::alerts_service;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::{now_local, today_local};
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;
use vitals_signals::signals_service;

async fn test_state() -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    {
        let mut conn = db.acquire().await.expect("conn");
        let all_on = Value::Object(
            modules_service::MODULE_REGISTRY
                .iter()
                .map(|spec| (spec.key.to_string(), Value::Bool(true)))
                .collect(),
        );
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            vec!["enabled_modules".into(), SqlVal::Json(all_on)],
        )
        .await
        .expect("seed modules");
        conn.commit().await.expect("commit modules");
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

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("toggle");
    conn.commit().await.expect("commit");
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> ToolOutcome {
    dispatch(name, args, state).await
}

fn value_of(out: ToolOutcome) -> Value {
    match out {
        ToolOutcome::Value(v) => v,
        ToolOutcome::Blocks(_) => panic!("unexpected blocks"),
        ToolOutcome::Error {
            message,
            validation,
        } => panic!("unexpected tool error: {message} (validation={validation})"),
    }
}

async fn call_value(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    value_of(call(state, name, args).await)
}

fn validation_of(out: ToolOutcome) -> String {
    match out {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(validation, "expected a validation error");
            message
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

// ── Signals ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn signals_log_list_filter_and_misparse() {
    let state = test_state().await;

    let written = call_value(
        &state,
        "save_signal",
        json!({
            "key": "caffeine_late",
            "kind": "exposure",
            "value_num": 200,
            "unit": "mg",
            "note": "кофе в 22",
            "at_time": "22:00",
            "on_date": "2026-07-20",
        }),
    )
    .await;
    assert!(written["id"].as_i64().unwrap() > 0);
    assert_eq!(written["key"], "caffeine_late");
    assert_eq!(written["kind"], "exposure");
    assert_eq!(written["at_time"], "22:00:00");
    assert_eq!(written["date"], "2026-07-20");
    assert_eq!(written["source"], "mcp");
    assert_eq!(written["misparse"], false);
    let batch_id = written["batch_id"].as_str().unwrap().to_string();

    let rows = call_value(&state, "get_signals", json!({})).await;
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["note"].clone())
            .collect::<Vec<_>>(),
        vec![json!("кофе в 22")]
    );
    assert_eq!(
        call_value(&state, "get_signals", json!({"kind": "symptom"})).await,
        json!([])
    );
    // Alias folds on read ("late_coffee" -> caffeine_late).
    assert_eq!(
        call_value(&state, "get_signals", json!({"key": "late_coffee"}))
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        call_value(&state, "get_signals", json!({"start_date": "2026-07-21"})).await,
        json!([])
    );

    // Bad kind is dropped by the batch parser and reported as an error.
    let bad = call_value(
        &state,
        "save_signal",
        json!({"key": "headache", "kind": "mood"}),
    )
    .await;
    assert_eq!(
        bad,
        json!({"error": "kind must be state, symptom or exposure, and key must be non-empty"})
    );

    // Marking the batch misparsed hides it from reads.
    let marked = call_value(
        &state,
        "save_signal",
        json!({"entry": "misparse", "batch_id": batch_id}),
    )
    .await;
    assert_eq!(marked, json!({"marked": 1, "batch_id": batch_id}));
    assert_eq!(
        call_value(&state, "get_signals", json!({})).await,
        json!([])
    );
}

#[tokio::test]
async fn signals_route_errors_gating_and_date_validation() {
    let state = test_state().await;

    assert_eq!(
        call_value(&state, "get_signals", json!({"view": "bogus"})).await,
        json!({"error": "unknown view 'bogus' — use one of: signals, day_context, proactive"})
    );
    assert_eq!(
        call_value(
            &state,
            "get_signals",
            json!({"view": "signals", "limit": 5, "on_date": "2026-07-20"})
        )
        .await,
        json!({"error": "get_signals(view='signals') does not take: on_date"})
    );
    assert_eq!(
        call_value(
            &state,
            "save_signal",
            json!({"entry": "signal", "key": "headache"})
        )
        .await,
        json!({"error": "save_signal(entry='signal') needs: kind"})
    );
    assert_eq!(
        call_value(
            &state,
            "save_signal",
            json!({"entry": "signal", "key": "headache", "kind": "symptom", "batch_id": "x"})
        )
        .await,
        json!({"error": "save_signal(entry='signal') does not take: batch_id"})
    );
    assert_eq!(
        call_value(&state, "save_signal", json!({"entry": "nope"})).await,
        json!({"error": "unknown entry 'nope' — use one of: signal, misparse, day_context"})
    );

    let message = validation_of(
        call(
            &state,
            "save_signal",
            json!({"key": "headache", "kind": "symptom", "on_date": "вчера"}),
        )
        .await,
    );
    assert_eq!(message, "on_date must be a YYYY-MM-DD date, got 'вчера'");

    let message = validation_of(
        call(
            &state,
            "get_signals",
            json!({"view": "day_context", "start_date": "05.10.2026"}),
        )
        .await,
    );
    assert!(
        message.starts_with("start_date must be a YYYY-MM-DD date, got '05.10.2026'"),
        "{message}"
    );

    // Module off: writes refuse, reads stay callable (hidden from the list only).
    set_module(&state, "signals", false).await;
    assert_eq!(
        call_value(
            &state,
            "save_signal",
            json!({"key": "headache", "kind": "symptom"})
        )
        .await,
        json!({"error": "module 'signals' is disabled"})
    );
    assert_eq!(
        call_value(&state, "get_signals", json!({})).await,
        json!([])
    );
}

#[tokio::test]
async fn signals_day_context_and_proactive_state() {
    let state = test_state().await;
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let day20 = Date::new(2026, 7, 20).unwrap();
    let day21 = Date::new(2026, 7, 21).unwrap();
    signals_service::set_day_context(
        &mut conn,
        day20,
        json!({"remote": true, "gym": false}),
        Some(json!({"where": "office", "gym": false})),
        "template",
    )
    .await
    .expect("seed day context");
    signals_service::set_day_context(
        &mut conn,
        day21,
        json!({"remote": false, "gym": true}),
        None,
        "manual",
    )
    .await
    .expect("seed day context 2");
    conn.commit().await.expect("commit");
    drop(conn);

    let rows = call_value(&state, "get_signals", json!({"view": "day_context"})).await;
    let dates: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["date"].as_str().unwrap())
        .collect();
    assert_eq!(dates, vec!["2026-07-21", "2026-07-20"]);
    assert_eq!(rows[0]["answers"], json!({"remote": false, "gym": true}));

    let ranged = call_value(
        &state,
        "get_signals",
        json!({"view": "day_context", "start_date": "2026-07-21"}),
    )
    .await;
    assert_eq!(ranged.as_array().unwrap().len(), 1);

    // An answer keeps the template's guess parked on the row.
    let written = call_value(
        &state,
        "save_signal",
        json!({
            "entry": "day_context",
            "answers": {"where": "remote", "gym": true},
            "on_date": "2026-07-20",
        }),
    )
    .await;
    assert_eq!(
        written["answers"],
        json!({"remote": true, "gym": true, "where": "remote"})
    );
    assert_eq!(written["planned"], json!({"where": "office", "gym": false}));

    // Invalid answers are refused atomically.
    let invalid = call_value(
        &state,
        "save_signal",
        json!({"entry": "day_context", "answers": {"where": "beach"}}),
    )
    .await;
    assert!(invalid["error"]
        .as_str()
        .unwrap()
        .contains("is not a day-context answer"));
    let invalid = call_value(
        &state,
        "save_signal",
        json!({"entry": "day_context", "answers": {"mood": "good"}}),
    )
    .await;
    assert!(invalid["error"]
        .as_str()
        .unwrap()
        .contains("is not a day-context answer"));
    let empty = call_value(
        &state,
        "save_signal",
        json!({"entry": "day_context", "answers": {}}),
    )
    .await;
    assert!(empty["error"]
        .as_str()
        .unwrap()
        .starts_with("answers must contain at least one of"));

    // Proactive state: defaults + notifications journal.
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO notifications (sent_at, category, dedupe_key, channel, payload) VALUES (?, ?, ?, ?, ?)",
        vitals_core::params![
            now_local(),
            "brief",
            "brief:2026-07-20",
            "telegram",
            json!({"text": "Доброе утро"}),
        ],
    )
    .await
    .expect("insert notification");
    conn.commit().await.expect("commit");
    drop(conn);

    let proactive = call_value(&state, "get_signals", json!({"view": "proactive"})).await;
    assert_eq!(proactive["enabled"], true);
    assert_eq!(proactive["prefs"]["daily_budget"], 4);
    assert_eq!(
        proactive["week_template"]
            .as_object()
            .unwrap()
            .keys()
            .count(),
        7
    );
    assert_eq!(proactive["week_template"]["sat"]["where"], "off");
    assert_eq!(
        proactive["recent_notifications"][0]["dedupe_key"],
        "brief:2026-07-20"
    );
    assert!(proactive["recent_notifications"][0]["sent_at"]
        .as_str()
        .unwrap()
        .contains('T'));
}

// ── Environment ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn environment_empty_states_settings_and_views() {
    let state = test_state().await;

    // Module gate: reads refuse when off.
    set_module(&state, "environment", false).await;
    assert_eq!(
        call_value(&state, "get_environment", json!({})).await,
        json!({"error": "module 'environment' is disabled"})
    );
    set_module(&state, "environment", true).await;

    let series = call_value(&state, "get_environment", json!({})).await;
    assert_eq!(series["granularity"], "hour");
    assert_eq!(series["columns"][0], "ts");
    assert_eq!(series["columns"][1], "co2_ppm");
    assert_eq!(series["rows"], json!([]));
    assert_eq!(series["count"], 0);
    assert_eq!(series["truncated"], false);
    assert_eq!(
        series["window"]["end"],
        today_local().strftime("%Y-%m-%d").to_string()
    );
    assert_eq!(series["thresholds"]["co2_bad"], 1400);

    let bad_granularity =
        call_value(&state, "get_environment", json!({"granularity": "sample"})).await;
    assert!(bad_granularity["error"]
        .as_str()
        .unwrap()
        .contains("granularity"));

    let message = validation_of(
        call(
            &state,
            "get_environment",
            json!({"start_date": "05.10.2026"}),
        )
        .await,
    );
    assert!(message.starts_with("start_date must be a YYYY-MM-DD date, got '05.10.2026'"));

    let message = validation_of(
        call(
            &state,
            "get_environment",
            json!({"view": "night", "on_date": "last night"}),
        )
        .await,
    );
    assert!(message.starts_with("on_date must be a YYYY-MM-DD date, got 'last night'"));

    let live = call_value(&state, "get_environment", json!({"view": "live"})).await;
    assert_eq!(live["station"]["status"], "never");
    assert_eq!(live["now"]["co2_zone"], "none");
    assert_eq!(live["thresholds"]["co2_warn"], 1000);

    let night = call_value(
        &state,
        "get_environment",
        json!({"view": "night", "on_date": "2026-09-30"}),
    )
    .await;
    assert_eq!(night["date"], "2026-09-30");
    assert_eq!(night["samples"], 0);
    assert!(night["note"].is_string());
    assert!(night.get("co2").is_none());
    assert_eq!(night["thresholds"]["temp_sleep_max"], 20.0);

    let alerts = call_value(&state, "get_environment", json!({"view": "alerts"})).await;
    assert_eq!(alerts["alerts"], json!([]));
    assert_eq!(alerts["hours"], 24);
    assert_eq!(alerts["active"], 0);

    let settings = call_value(&state, "get_environment", json!({"view": "settings"})).await;
    assert_eq!(settings["co2_ok_max"], 800);
    assert_eq!(settings["co2_good_max"], 800);
    assert_eq!(
        settings["night_window"],
        json!({"start": "00:00", "end": "12:00"})
    );

    let vs_sleep = call_value(
        &state,
        "get_environment",
        json!({"view": "vs_sleep", "start_date": "2026-10-01", "end_date": "2026-10-02"}),
    )
    .await;
    assert_eq!(vs_sleep["rows"], json!([]));
    assert_eq!(
        vs_sleep["window"],
        json!({"start": "2026-10-01", "end": "2026-10-02"})
    );

    assert_eq!(
        call_value(
            &state,
            "get_environment",
            json!({"view": "live", "hours": 24})
        )
        .await,
        json!({"error": "get_environment(view='live') does not take: hours"})
    );
    assert_eq!(
        call_value(&state, "get_environment", json!({"view": "x"})).await,
        json!({"error": "unknown view 'x' — use one of: series, live, night, vs_sleep, alerts, settings"})
    );
}

// ── Alerts ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn alerts_active_views_and_lifecycle() {
    let state = test_state().await;
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let first = alerts_service::raise_alert(
        &mut conn,
        "labs",
        "warn",
        "Калий низкий",
        "test.key",
        "",
        false,
    )
    .await
    .expect("raise");
    let first_id = first.int("id").unwrap();
    conn.commit().await.expect("commit");
    drop(conn);

    let active = call_value(&state, "get_alerts", json!({})).await;
    let arr = active.as_array().expect("get_alerts always returns a list");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], first_id);
    assert_eq!(arr[0]["severity"], "warn");
    assert_eq!(arr[0]["message"], "Калий низкий");
    assert_eq!(arr[0]["alert_key"], "test.key");

    let filtered = call_value(&state, "get_alerts", json!({"domain": "labs"})).await;
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    let filtered = call_value(&state, "get_alerts", json!({"domain": "weight"})).await;
    assert_eq!(filtered, json!([]));

    // Route arg validation is wrapped in a list for list-returning get_alerts.
    assert_eq!(
        call_value(
            &state,
            "get_alerts",
            json!({"view": "active", "domain": "labs", "category": "glp1"})
        )
        .await,
        json!([{"error": "get_alerts(view='active') does not take: category"}])
    );
    assert_eq!(
        call_value(&state, "get_alerts", json!({"view": "bogus"})).await,
        json!([{"error": "unknown view 'bogus' — use one of: active, rules, check, supplement"}])
    );

    // Resolve one.
    let resolved = call_value(
        &state,
        "manage_alerts",
        json!({"action": "resolve", "alert_id": first_id}),
    )
    .await;
    assert!(resolved["resolved_at"].is_string());
    assert!(resolved["override_at"].is_null() || resolved.get("override_at").is_none());
    assert_eq!(call_value(&state, "get_alerts", json!({})).await, json!([]));
    assert_eq!(
        call_value(
            &state,
            "manage_alerts",
            json!({"action": "resolve", "alert_id": 9999})
        )
        .await,
        json!({"error": "Alert 9999 not found"})
    );

    // Override keeps the alert active.
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let second =
        alerts_service::raise_alert(&mut conn, "weight", "block", "Конфликт", "kept", "", false)
            .await
            .expect("raise second");
    let second_id = second.int("id").unwrap();
    conn.commit().await.expect("commit");
    drop(conn);
    let overridden = call_value(
        &state,
        "manage_alerts",
        json!({"action": "override", "alert_id": second_id}),
    )
    .await;
    assert!(overridden["override_at"].is_string());
    let active = call_value(&state, "get_alerts", json!({"view": "active"})).await;
    assert_eq!(active.as_array().unwrap().len(), 1);
    assert_eq!(active[0]["id"], second_id);
    assert!(active[0]["override_at"].is_string());
    assert_eq!(
        call_value(
            &state,
            "manage_alerts",
            json!({"action": "override", "alert_id": 9999})
        )
        .await,
        json!({"error": "Alert 9999 not found"})
    );
}

#[tokio::test]
async fn alerts_resolve_all_preview_confirm_and_route_errors() {
    let state = test_state().await;
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    for (domain, key, message) in [
        ("weight", "w1", "Вес 1"),
        ("weight", "w2", "Вес 2"),
        ("labs", "l1", "Калий"),
    ] {
        alerts_service::raise_alert(&mut conn, domain, "warn", message, key, "", false)
            .await
            .expect("raise");
    }
    conn.commit().await.expect("commit");
    drop(conn);

    // Preview: no side effects.
    let preview = call_value(
        &state,
        "manage_alerts",
        json!({"action": "resolve_all", "domain": "weight"}),
    )
    .await;
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["confirm_required"], true);
    assert_eq!(preview["action"], "resolve_all");
    assert_eq!(preview["domain"], "weight");
    assert_eq!(preview["count"], 2);
    assert_eq!(preview["sample_messages"], json!(["Вес 2", "Вес 1"]));
    assert_eq!(
        preview["hint"],
        "To resolve all 2 active alerts, call manage_alerts with {\"action\": \"resolve_all\", \"domain\": \"weight\", \"confirm\": true}."
    );
    assert_eq!(
        call_value(&state, "get_alerts", json!({}))
            .await
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Preview for all alerts mentions domain=None.
    let preview_all = call_value(
        &state,
        "manage_alerts",
        json!({"action": "resolve_all", "confirm": false}),
    )
    .await;
    assert_eq!(preview_all["domain"], Value::Null);
    assert_eq!(preview_all["count"], 3);
    assert_eq!(
        preview_all["hint"],
        "To resolve all 3 active alerts, call manage_alerts with {\"action\": \"resolve_all\", \"confirm\": true}."
    );

    // Confirm resolves only the requested domain.
    let done = call_value(
        &state,
        "manage_alerts",
        json!({"action": "resolve_all", "domain": "weight", "confirm": true}),
    )
    .await;
    assert_eq!(done, json!({"resolved": 2, "domain": "weight"}));
    let left = call_value(&state, "get_alerts", json!({})).await;
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_eq!(left[0]["alert_key"], "l1");
    assert_eq!(left[0]["message"], "Калий");

    let done_all = call_value(
        &state,
        "manage_alerts",
        json!({"action": "resolve_all", "confirm": true}),
    )
    .await;
    assert_eq!(done_all, json!({"resolved": 1, "domain": null}));
    assert_eq!(call_value(&state, "get_alerts", json!({})).await, json!([]));

    // Route errors.
    assert_eq!(
        call_value(&state, "manage_alerts", json!({"action": "resolve"})).await,
        json!({"error": "manage_alerts(action='resolve') needs: alert_id"})
    );
    assert_eq!(
        call_value(
            &state,
            "manage_alerts",
            json!({"action": "resolve", "alert_id": 1, "domain": "labs"})
        )
        .await,
        json!({"error": "manage_alerts(action='resolve') does not take: domain"})
    );
    assert_eq!(
        call_value(
            &state,
            "manage_alerts",
            json!({"action": "resolve_all", "alert_id": 1})
        )
        .await,
        json!({"error": "manage_alerts(action='resolve_all') does not take: alert_id"})
    );
    assert_eq!(
        call_value(&state, "manage_alerts", json!({"action": "nope"})).await,
        json!({"error": "unknown action 'nope' — use one of: resolve, override, resolve_all"})
    );
}

#[tokio::test]
async fn alerts_rules_and_conflict_check_views() {
    let state = test_state().await;
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let rule_id = conn
        .insert(
            "INSERT INTO conflict_rules (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, category, active) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vitals_core::params![
                "test_rule",
                "hard_block",
                "labs",
                json!({"marker": "potassium", "op": ">=", "value": 5.5}),
                "supplements",
                json!({"key": "ace_inhibitor"}),
                "block",
                "Potassium is elevated",
                "lab_safety",
                true,
            ],
        )
        .await
        .expect("insert rule");
    conn.commit().await.expect("commit");
    drop(conn);

    let rules = call_value(&state, "get_alerts", json!({"view": "rules"})).await;
    let rules = rules.as_array().expect("rules list");
    let rule = rules
        .iter()
        .find(|r| r["id"] == rule_id)
        .expect("inserted rule");
    assert_eq!(rule["code"], "test_rule");
    assert_eq!(rule["rule_type"], "hard_block");
    assert_eq!(rule["active"], true);
    assert_eq!(rule["firing"], false);
    assert_eq!(rule["condition_a"]["marker"], "potassium");

    // Filtering by either domain side and category.
    let by_domain = call_value(
        &state,
        "get_alerts",
        json!({"view": "rules", "domain": "supplements"}),
    )
    .await;
    assert!(by_domain
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id"] == rule_id));
    let by_category = call_value(
        &state,
        "get_alerts",
        json!({"view": "rules", "category": "other"}),
    )
    .await;
    assert!(!by_category
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id"] == rule_id));

    // An unresolved alert with alert_key conflict:<id> marks the rule firing.
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    alerts_service::raise_alert(
        &mut conn,
        "labs",
        "block",
        "Potassium is elevated",
        &format!("conflict:{rule_id}"),
        "p1",
        false,
    )
    .await
    .expect("raise");
    conn.commit().await.expect("commit");
    drop(conn);
    let rules = call_value(&state, "get_alerts", json!({"view": "rules"})).await;
    let rule = rules
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == rule_id)
        .expect("rule");
    assert_eq!(rule["firing"], true);

    // check view: missing args, unknown domain, and a valid evaluation.
    assert_eq!(
        call_value(
            &state,
            "get_alerts",
            json!({"view": "check", "domain": "labs", "category": "x"})
        )
        .await,
        json!([{"error": "get_alerts(view='check') does not take: category"}])
    );
    assert_eq!(
        call_value(
            &state,
            "get_alerts",
            json!({"view": "check", "domain": "labs"})
        )
        .await,
        json!([{"error": "get_alerts(view='check') needs: payload"}])
    );
    assert_eq!(
        call_value(
            &state,
            "get_alerts",
            json!({"view": "check", "payload": {}})
        )
        .await,
        json!([{"error": "get_alerts(view='check') needs: domain"}])
    );
    let unknown = call_value(
        &state,
        "get_alerts",
        json!({"view": "check", "domain": "nope", "payload": {}}),
    )
    .await;
    let unknown = unknown.as_array().unwrap();
    assert_eq!(unknown.len(), 1);
    assert!(unknown[0]["error"]
        .as_str()
        .unwrap()
        .starts_with("Unknown domain 'nope'. Use one of: "));

    let checked = call_value(
        &state,
        "get_alerts",
        json!({"view": "check", "domain": "labs", "payload": {"marker": "Калий", "value": 5.5}}),
    )
    .await;
    assert!(checked.is_array());
    assert!(checked.get("error").is_none());

    // supplement view validates its own argument.
    assert_eq!(
        call_value(&state, "get_alerts", json!({"view": "supplement"})).await,
        json!([{"error": "get_alerts(view='supplement') needs: supplement_name"}])
    );
    let supplement = call_value(
        &state,
        "get_alerts",
        json!({"view": "supplement", "supplement_name": "Железо"}),
    )
    .await;
    assert!(supplement.is_array());
}

#[tokio::test]
async fn get_alerts_db_errors_return_tool_error() {
    let healthy = test_state().await;
    // Domain validation stays a non-error Value list.
    let bad_domain = call_value(
        &healthy,
        "get_alerts",
        json!({"view": "check", "domain": "bogus", "payload": {}}),
    )
    .await;
    assert!(bad_domain[0]["error"]
        .as_str()
        .unwrap_or("")
        .contains("Unknown domain"));

    let state = test_state().await;
    state.db.close().await;
    for (label, args) in [
        ("active", json!({"view": "active"})),
        ("rules", json!({"view": "rules"})),
        (
            "check",
            json!({"view": "check", "domain": "labs", "payload": {}}),
        ),
        (
            "supplement",
            json!({"view": "supplement", "supplement_name": "iron"}),
        ),
    ] {
        match dispatch("get_alerts", args, &state).await {
            ToolOutcome::Error {
                message,
                validation,
            } => {
                assert!(
                    !validation,
                    "get_alerts({label}): expected non-validation error"
                );
                assert!(
                    !message.contains("pool closed") && !message.contains("sqlite"),
                    "get_alerts({label}): raw DB error leaked: {message}"
                );
            }
            other => panic!("get_alerts({label}): expected ToolOutcome::Error, got {other:?}"),
        }
    }
}
