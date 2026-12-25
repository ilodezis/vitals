//! The plan step tools and the weight phase on the profile tool.

use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;
use vitals_core::migrate::migrate;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};

async fn test_state() -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    let web = WebConfig {
        session_secret: "test-session-secret".to_string(),
        auth_username: "tester".to_string(),
        auth_password_hash: String::new(),
        session_ttl: 3600,
        cookie_secure: false,
        cookie_samesite: "lax".to_string(),
        mcp_client_id: "vitals-claude-connector".to_string(),
        mcp_client_secret: "test-mcp-secret".to_string(),
        mcp_redirect_hosts: vec![],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    match dispatch(name, args, state).await {
        ToolOutcome::Value(value) => value,
        other => panic!("{name}: {other:?}"),
    }
}

#[tokio::test]
async fn steps_are_saved_read_and_deleted() {
    let state = test_state().await;
    let draw = json!({"title": "Check-up", "on_date": "2026-03-10", "domain": "labs"});
    let draw = call(&state, "save_plan_step", draw).await;
    let creatine = json!({
        "title": "Follow-up", "on_date": "2026-03-10", "remind_at": "20:00",
        "note": "ask about sleep", "after_step_id": draw["id"]
    });
    let creatine = call(&state, "save_plan_step", creatine).await;
    assert_eq!(creatine["waiting_for"], "Check-up");

    let edit = json!({"record_id": creatine["id"], "clear": ["note"], "on_date": "2026-03-11"});
    let edited = call(&state, "save_plan_step", edit).await;
    assert!(edited["note"].is_null());
    assert_eq!(edited["date"], "2026-03-11");
    assert_eq!(edited["remind_at"], "20:00");

    let done = json!({"record_id": draw["id"], "status": "done"});
    assert_eq!(call(&state, "save_plan_step", done).await["status"], "done");
    for (status, count) in [("open", 1), ("done", 1), ("cancelled", 0), ("all", 2)] {
        let rows = call(&state, "get_plan_steps", json!({"status": status})).await;
        assert_eq!(rows["steps"].as_array().unwrap().len(), count, "{status}");
    }

    for bad in [
        json!({"title": "No date"}),
        json!({"on_date": "2026-03-10"}),
        json!({"record_id": 99, "title": "x"}),
        json!({"record_id": creatine["id"], "clear": ["title"]}),
        json!({"record_id": creatine["id"], "title": "Changed", "status": "maybe"}),
    ] {
        let refused = call(&state, "save_plan_step", bad.clone()).await;
        assert!(refused["error"].is_string(), "{bad} -> {refused}");
    }
    let rows = call(&state, "get_plan_steps", json!({})).await;
    assert_eq!(
        rows["steps"][0]["title"], "Follow-up",
        "a refused edit leaves no trace"
    );

    let gone = json!({"domain": "plan_step", "record_id": creatine["id"], "confirm": true});
    assert_eq!(call(&state, "delete_record", gone).await["deleted"], true);
}

#[tokio::test]
async fn the_profile_tool_switches_the_weight_phase() {
    let state = test_state().await;
    for bad in [
        json!({"weight_phase": "maintain"}),
        json!({"weight_min_kg": 70.0, "weight_max_kg": 71.0}),
        json!({"weight_phase": "bulk"}),
    ] {
        let refused = call(&state, "update_user_profile", bad.clone()).await;
        assert!(refused["error"].is_string(), "{bad} -> {refused}");
    }
    let hold = json!({"weight_phase": "maintain", "weight_min_kg": 70.0, "weight_max_kg": 71.0});
    let profile = call(&state, "update_user_profile", hold).await;
    assert_eq!(
        profile["weight_phase"],
        json!({"mode": "maintain", "min_kg": 70.0, "max_kg": 71.0})
    );
    let today = call(&state, "get_today", json!({})).await;
    assert_eq!(today["phase"]["max_kg"], 71.0);
    let profile = call(
        &state,
        "update_user_profile",
        json!({"weight_phase": "goal"}),
    )
    .await;
    assert_eq!(profile["weight_phase"]["mode"], "goal");
}
