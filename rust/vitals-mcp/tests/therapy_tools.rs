use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::now_local;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;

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

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    match dispatch(name, args, state).await {
        ToolOutcome::Value(v) => v,
        other => panic!("expected value outcome, got {other:?}"),
    }
}

async fn validation_error(state: &Arc<AppState>, name: &str, args: Value) -> String {
    match dispatch(name, args, state).await {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(validation, "expected validation error, got {message}");
            message
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

async fn sync_hrt_catalog(state: &Arc<AppState>) {
    let mut conn = state.db.acquire().await.expect("conn");
    vitals_therapy::hrt_catalog::sync_catalog(&mut conn)
        .await
        .expect("catalog");
    let _ = conn.commit().await;
}

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("module");
    let _ = conn.commit().await;
}

async fn add_block_rule(state: &Arc<AppState>, domain: &str, message: &str) {
    let mut conn = state.db.acquire().await.expect("conn");
    let now = now_local();
    conn.insert(
        "INSERT INTO conflict_rules (rule_type, domain_a, condition_a, domain_b, \
         condition_b, severity, message, active, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::from("hard_block"),
            SqlVal::from(domain),
            SqlVal::Json(json!({})),
            SqlVal::from(domain),
            SqlVal::Json(json!({})),
            SqlVal::from("block"),
            SqlVal::from(message),
            SqlVal::Bool(true),
            SqlVal::DateTime(now),
            SqlVal::DateTime(now),
        ],
    )
    .await
    .expect("rule");
    let _ = conn.commit().await;
}

#[tokio::test]
async fn glp1_logs_empty_and_date_validation() {
    let state = test_state().await;
    let logs = call(&state, "get_glp1_logs", json!({})).await;
    assert_eq!(
        logs,
        json!({"injections": [], "dose_phases": [], "side_effects": []})
    );
    let msg = validation_error(&state, "get_glp1_logs", json!({"start_date": "вчера"})).await;
    assert_eq!(msg, "start_date must be a YYYY-MM-DD date, got 'вчера'");
}

#[tokio::test]
async fn save_glp1_module_gate_and_routing_errors() {
    let state = test_state().await;
    set_module(&state, "glp1", false).await;
    let due = call(
        &state,
        "save_glp1",
        json!({"entry": "injection", "drug": "semaglutide", "dose_mg": 0.5}),
    )
    .await;
    assert_eq!(due, json!({"error": "module 'glp1' is disabled"}));

    let state = test_state().await;
    assert_eq!(
        call(&state, "save_glp1", json!({"entry": "bogus"})).await,
        json!({"error": "unknown entry 'bogus' — use one of: injection, side_effect, dose_phase, close_phase"})
    );
    assert_eq!(
        call(
            &state,
            "save_glp1",
            json!({"entry": "injection", "drug": "semaglutide", "dose_mg": 0.5, "effect_type": "nausea"})
        )
        .await,
        json!({"error": "save_glp1(entry='injection') does not take: effect_type"})
    );
    assert_eq!(
        call(&state, "save_glp1", json!({"entry": "injection"})).await,
        json!({"error": "save_glp1(entry='injection') needs: dose_mg, drug"})
    );
    assert_eq!(
        call(
            &state,
            "save_glp1",
            json!({"entry": "side_effect", "record_id": 1, "effect_type": "nausea", "severity": 2})
        )
        .await,
        json!({"error": "save_glp1(entry='side_effect') does not take record_id"})
    );
    let msg = validation_error(
        &state,
        "save_glp1",
        json!({"entry": "injection", "drug": "semaglutide", "dose_mg": 0.5, "on_date": "вчера"}),
    )
    .await;
    assert_eq!(msg, "on_date must be a YYYY-MM-DD date, got 'вчера'");
}

#[tokio::test]
async fn save_glp1_injections_phases_and_side_effects() {
    let state = test_state().await;
    let created = call(
        &state,
        "save_glp1",
        json!({
            "entry": "injection", "drug": "semaglutide", "dose_mg": 0.5,
            "on_date": "2026-07-01", "site": "abdomen_left",
            "site_x": 0.3, "site_y": 0.6, "note": "first",
        }),
    )
    .await;
    assert_eq!(created["date"], json!("2026-07-01"));
    assert_eq!(created["drug"], json!("semaglutide"));
    assert_eq!(created["dose_mg"], json!(0.5));
    assert_eq!(created["site"], json!("abdomen_left"));
    assert_eq!(created["site_x"], json!(0.3));
    assert_eq!(created["site_y"], json!(0.6));
    assert_eq!(created["source"], json!("manual"));
    assert!(created.get("domain").is_none());
    assert!(created.get("created_at").is_none());
    let inj_id = created["id"].as_i64().unwrap();

    let without_site = call(
        &state,
        "save_glp1",
        json!({
            "entry": "injection", "drug": "semaglutide", "dose_mg": 0.25,
            "on_date": "2026-07-02",
        }),
    )
    .await;
    assert!(without_site.as_object().unwrap().contains_key("site"));
    assert!(without_site["site"].is_null());

    let updated = call(
        &state,
        "save_glp1",
        json!({"entry": "injection", "record_id": inj_id, "dose_mg": 1.0}),
    )
    .await;
    assert_eq!(updated["id"], json!(inj_id));
    assert_eq!(updated["dose_mg"], json!(1.0));
    assert_eq!(updated["date"], json!("2026-07-01"));
    assert_eq!(updated["site"], json!("abdomen_left"));
    assert_eq!(updated["site_x"], json!(0.3));
    assert_eq!(updated["note"], json!("first"));

    let moved = call(
        &state,
        "save_glp1",
        json!({"entry": "injection", "record_id": inj_id, "site": "thigh_right"}),
    )
    .await;
    assert_eq!(moved["site"], json!("thigh_right"));
    assert!(moved.get("site_x").is_none());
    assert!(moved.get("site_y").is_none());

    let missing = call(
        &state,
        "save_glp1",
        json!({"entry": "injection", "record_id": 9999, "dose_mg": 1.0}),
    )
    .await;
    assert_eq!(missing, json!({"error": "Injection 9999 not found"}));

    let se = call(
        &state,
        "save_glp1",
        json!({
            "entry": "side_effect", "effect_type": "nausea", "severity": 2,
            "on_date": "2026-07-03", "note": "mild",
        }),
    )
    .await;
    assert_eq!(se["effect_type"], json!("nausea"));
    assert_eq!(se["severity"], json!(2));
    assert_eq!(se["date"], json!("2026-07-03"));
    assert_eq!(se["source"], json!("manual"));

    let empty_drug = call(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase", "start_date": "2026-07-01",
            "drug": "   ", "dose_mg": 0.25,
        }),
    )
    .await;
    assert_eq!(empty_drug, json!({"error": "drug is required"}));
    let bad_dose = call(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase", "start_date": "2026-07-01",
            "drug": "semaglutide", "dose_mg": 0,
        }),
    )
    .await;
    assert_eq!(
        bad_dose,
        json!({"error": "dose_mg must be a positive number"})
    );

    let phase = call(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase", "start_date": "2026-07-01",
            "drug": "semaglutide", "dose_mg": 0.25, "note": "start",
        }),
    )
    .await;
    assert_eq!(phase["start_date"], json!("2026-07-01"));
    assert_eq!(phase["drug"], json!("semaglutide"));
    assert_eq!(phase["dose_mg"], json!(0.25));
    assert!(phase.get("end_date").is_none());
    let phase_id = phase["id"].as_i64().unwrap();
    let phase2 = call(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase", "start_date": "2026-08-01",
            "drug": "semaglutide", "dose_mg": 0.5,
        }),
    )
    .await;
    let phase2_id = phase2["id"].as_i64().unwrap();

    let logs = call(&state, "get_glp1_logs", json!({"limit": 10})).await;
    let phases = logs["dose_phases"].as_array().unwrap();
    assert_eq!(phases[0]["id"], json!(phase2_id));
    assert_eq!(phases[1]["id"], json!(phase_id));
    assert_eq!(phases[1]["end_date"], json!("2026-07-31"));
    assert_eq!(logs["injections"].as_array().unwrap().len(), 2);
    assert_eq!(logs["side_effects"].as_array().unwrap().len(), 1);

    let closed = call(
        &state,
        "save_glp1",
        json!({"entry": "close_phase", "record_id": phase2_id, "end_date": "2026-08-15"}),
    )
    .await;
    assert_eq!(closed["end_date"], json!("2026-08-15"));
    let too_early = call(
        &state,
        "save_glp1",
        json!({"entry": "close_phase", "record_id": phase2_id, "end_date": "2026-07-15"}),
    )
    .await;
    assert_eq!(
        too_early,
        json!({"error": "end_date is before the phase's start (2026-08-01)"})
    );
    let missing_phase = call(
        &state,
        "save_glp1",
        json!({"entry": "close_phase", "record_id": 9999}),
    )
    .await;
    assert_eq!(missing_phase, json!({"error": "No such dose phase"}));
}

#[tokio::test]
async fn save_glp1_conflict_payload_and_override() {
    let state = test_state().await;
    add_block_rule(&state, "glp1", "Simulated block").await;
    let blocked = call(
        &state,
        "save_glp1",
        json!({
            "entry": "injection", "drug": "semaglutide", "dose_mg": 0.5,
            "on_date": "2026-07-01",
        }),
    )
    .await;
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["message"], json!("Simulated block"));
    assert_eq!(blocked["violations"][0]["severity"], json!("block"));
    assert_eq!(
        blocked["hint"],
        json!("Retry the same call with override=true to save anyway.")
    );
    let logs = call(&state, "get_glp1_logs", json!({})).await;
    assert_eq!(logs["injections"], json!([]));

    let kept = call(
        &state,
        "save_glp1",
        json!({
            "entry": "injection", "drug": "semaglutide", "dose_mg": 0.5,
            "on_date": "2026-07-01", "override": true,
        }),
    )
    .await;
    assert_eq!(kept["drug"], json!("semaglutide"));
    let logs = call(&state, "get_glp1_logs", json!({})).await;
    assert_eq!(logs["injections"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn hrt_logs_views_and_validation() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    assert_eq!(
        call(&state, "get_hrt", json!({})).await,
        json!({"doses": [], "side_effects": [], "active_cycle": null})
    );
    assert_eq!(
        call(&state, "get_hrt", json!({"view": "cycles"})).await,
        json!({"cycles": []})
    );
    assert_eq!(
        call(&state, "get_hrt", json!({"view": "bogus"})).await,
        json!({"error": "unknown view 'bogus' — use one of: logs, cycles"})
    );
    assert_eq!(
        call(
            &state,
            "get_hrt",
            json!({"view": "cycles", "start_date": "2026-06-01"})
        )
        .await,
        json!({"error": "get_hrt(view='cycles') does not take: start_date"})
    );
    let msg = validation_error(&state, "get_hrt", json!({"end_date": "01.07.2026"})).await;
    assert_eq!(msg, "end_date must be a YYYY-MM-DD date, got '01.07.2026'");
}

#[tokio::test]
async fn save_hrt_doses_and_side_effects() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    let created = call(
        &state,
        "save_hrt",
        json!({
            "entry": "dose", "compound_key": "testosterone_enanthate",
            "volume_ml": 1.0, "on_date": "2026-06-01",
            "brand": "Pharmacom", "site": "glute_left", "note": "first",
        }),
    )
    .await;
    assert_eq!(created["dose"], json!(250.0));
    assert_eq!(created["unit"], json!("mg"));
    assert_eq!(created["brand"], json!("Pharmacom"));
    assert_eq!(created["volume_ml"], json!(1.0));
    assert_eq!(created["date"], json!("2026-06-01"));
    assert_eq!(created["source"], json!("manual"));
    assert!(created.get("domain").is_none());
    let dose_id = created["id"].as_i64().unwrap();

    let updated = call(
        &state,
        "save_hrt",
        json!({"entry": "dose", "record_id": dose_id, "dose": 200.0}),
    )
    .await;
    assert_eq!(updated["dose"], json!(200.0));
    assert_eq!(updated["date"], json!("2026-06-01"));
    assert_eq!(updated["site"], json!("glute_left"));
    assert_eq!(updated["note"], json!("first"));
    assert_eq!(updated["compound_key"], json!("testosterone_enanthate"));

    let recomputed = call(
        &state,
        "save_hrt",
        json!({
            "entry": "dose", "record_id": dose_id,
            "volume_ml": 0.5, "concentration_mg_ml": 250.0,
        }),
    )
    .await;
    assert_eq!(recomputed["dose"], json!(125.0));

    let missing = call(
        &state,
        "save_hrt",
        json!({"entry": "dose", "record_id": 9999, "dose": 1.0}),
    )
    .await;
    assert_eq!(missing, json!({"error": "HRT dose 9999 not found"}));

    let se = call(
        &state,
        "save_hrt",
        json!({
            "entry": "side_effect", "effect_type": "акне", "severity": 2,
            "on_date": "2026-07-02",
        }),
    )
    .await;
    assert_eq!(se["effect_type"], json!("акне"));
    assert_eq!(se["severity"], json!(2));
    let bad = call(
        &state,
        "save_hrt",
        json!({
            "entry": "side_effect", "effect_type": "акне", "severity": 9,
            "on_date": "2026-07-02",
        }),
    )
    .await;
    assert_eq!(bad, json!({"error": "severity must be between 1 and 5"}));
    let logs = call(&state, "get_hrt", json!({})).await;
    assert_eq!(logs["doses"].as_array().unwrap().len(), 1);
    assert_eq!(logs["side_effects"].as_array().unwrap().len(), 1);
    assert_eq!(logs["side_effects"][0]["effect_type"], json!("акне"));
    assert_eq!(logs["active_cycle"], Value::Null);
    let glp = call(&state, "get_glp1_logs", json!({})).await;
    assert_eq!(glp["side_effects"], json!([]));
}

#[tokio::test]
async fn save_hrt_cycles_items_views_and_close() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    let cycle = call(
        &state,
        "save_hrt",
        json!({
            "entry": "cycle", "kind": "course", "start_date": "2026-06-01",
            "name": "Test", "note": "course note",
        }),
    )
    .await;
    assert_eq!(cycle["name"], json!("Test"));
    assert_eq!(cycle["kind"], json!("course"));
    assert_eq!(cycle["start_date"], json!("2026-06-01"));
    assert_eq!(cycle["source"], json!("manual"));
    assert!(cycle.get("items").is_none());
    let cycle_id = cycle["id"].as_i64().unwrap();

    let no_plan = call(
        &state,
        "save_hrt",
        json!({"entry": "cycle_item", "cycle_id": cycle_id, "compound_key": "oxandrolone"}),
    )
    .await;
    assert_eq!(
        no_plan,
        json!({"error": "provide schedule, or both dose and interval_days"})
    );
    let missing_cycle = call(
        &state,
        "save_hrt",
        json!({
            "entry": "cycle_item", "cycle_id": 9999,
            "compound_key": "oxandrolone", "dose": 20, "interval_days": 1,
        }),
    )
    .await;
    assert_eq!(missing_cycle, json!({"error": "cycle 9999 not found"}));

    let item = call(
        &state,
        "save_hrt",
        json!({
            "entry": "cycle_item", "cycle_id": cycle_id,
            "compound_key": "testosterone_enanthate", "dose": 250.0,
            "interval_days": 3.5, "duration_days": 28,
            "start_offset_days": 14, "note": "wk3",
        }),
    )
    .await;
    assert_eq!(item["compound_key"], json!("testosterone_enanthate"));
    assert_eq!(item["unit"], json!("mg"));
    assert_eq!(item["start_offset_days"], json!(14));
    assert_eq!(item["cycle_id"], json!(cycle_id));
    assert_eq!(
        item["schedule"],
        json!([{"dose": 250.0, "interval_days": 3.5, "duration_days": 28}])
    );

    let ramp = call(
        &state,
        "save_hrt",
        json!({
            "entry": "cycle_item", "cycle_id": cycle_id,
            "compound_key": "testosterone_cypionate",
            "schedule": [
                {"dose": 100.0, "interval_days": 7.0, "duration_days": 28},
                {"dose": 150.0, "interval_days": 7.0},
            ],
        }),
    )
    .await;
    assert_eq!(ramp["schedule"].as_array().unwrap().len(), 2);

    let cycles = call(&state, "get_hrt", json!({"view": "cycles"})).await;
    assert_eq!(cycles["cycles"].as_array().unwrap().len(), 1);
    assert_eq!(cycles["cycles"][0]["name"], json!("Test"));
    assert_eq!(cycles["cycles"][0]["items"].as_array().unwrap().len(), 2);
    let logs = call(&state, "get_hrt", json!({})).await;
    assert_eq!(logs["active_cycle"]["id"], json!(cycle_id));
    assert_eq!(logs["active_cycle"]["items"].as_array().unwrap().len(), 2);

    let closed = call(
        &state,
        "save_hrt",
        json!({"entry": "close_cycle", "cycle_id": cycle_id, "end_date": "2026-07-01"}),
    )
    .await;
    assert_eq!(closed["end_date"], json!("2026-07-01"));
    let logs = call(&state, "get_hrt", json!({})).await;
    assert_eq!(logs["active_cycle"], Value::Null);

    let early = call(
        &state,
        "save_hrt",
        json!({"entry": "close_cycle", "cycle_id": cycle_id, "end_date": "2026-05-01"}),
    )
    .await;
    assert_eq!(
        early,
        json!({"error": "end_date cannot be before the cycle's start date"})
    );
    let missing = call(
        &state,
        "save_hrt",
        json!({"entry": "close_cycle", "cycle_id": 9999}),
    )
    .await;
    assert_eq!(missing, json!({"error": "cycle 9999 not found"}));
}

#[tokio::test]
async fn save_hrt_module_gate_routing_conflict_and_dates() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    assert_eq!(
        call(&state, "save_hrt", json!({"entry": "bogus"})).await,
        json!({"error": "unknown entry 'bogus' — use one of: dose, side_effect, cycle, cycle_item, close_cycle"})
    );
    assert_eq!(
        call(
            &state,
            "save_hrt",
            json!({"entry": "side_effect", "record_id": 1, "effect_type": "acne", "severity": 2})
        )
        .await,
        json!({"error": "save_hrt(entry='side_effect') does not take record_id"})
    );
    assert_eq!(
        call(&state, "save_hrt", json!({"entry": "dose"})).await,
        json!({"error": "save_hrt(entry='dose') needs: compound_key"})
    );
    assert_eq!(
        call(
            &state,
            "save_hrt",
            json!({
                "entry": "dose", "compound_key": "testosterone_enanthate",
                "dose": 250.0, "effect_type": "acne",
            })
        )
        .await,
        json!({"error": "save_hrt(entry='dose') does not take: effect_type"})
    );
    let msg = validation_error(
        &state,
        "save_hrt",
        json!({
            "entry": "dose", "compound_key": "testosterone_enanthate",
            "dose": 250.0, "on_date": "вчера",
        }),
    )
    .await;
    assert_eq!(msg, "on_date must be a YYYY-MM-DD date, got 'вчера'");

    add_block_rule(&state, "hrt", "Simulated block").await;
    let blocked = call(
        &state,
        "save_hrt",
        json!({
            "entry": "dose", "compound_key": "testosterone_enanthate",
            "dose": 250.0, "on_date": "2026-06-01",
        }),
    )
    .await;
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["violations"][0]["severity"], json!("block"));
    let kept = call(
        &state,
        "save_hrt",
        json!({
            "entry": "dose", "compound_key": "testosterone_enanthate",
            "dose": 250.0, "on_date": "2026-06-01", "override": true,
        }),
    )
    .await;
    assert_eq!(kept["dose"], json!(250.0));

    set_module(&state, "hrt", false).await;
    let due = call(
        &state,
        "save_hrt",
        json!({"entry": "dose", "compound_key": "testosterone_enanthate", "dose": 250.0}),
    )
    .await;
    assert_eq!(due, json!({"error": "module 'hrt' is disabled"}));
}
