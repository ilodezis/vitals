//! Surface-completeness tests for the consolidated MCP manifest (47 tools,
//! 2 resources, 1 prompt) and its local dispatch table.

use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;
use vitals_core::migrate::migrate;
use vitals_mcp::spec;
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
        session_ttl: 30 * 24 * 3600,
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

#[test]
fn manifest_matches_the_consolidated_python_surface() {
    let m = spec::manifest();
    assert_eq!(m.server_name, "Vitals");
    assert_eq!(m.tools.len(), 47);
    assert_eq!(m.resources.len(), 2);
    assert_eq!(m.prompts.len(), 1);
    let instructions = m.instructions.as_deref().unwrap_or("");
    assert!(200 <= instructions.len() && instructions.len() <= 2500);
    for needle in [
        "get_today",
        "export_data",
        "get_full_snapshot",
        "get_trend",
        "delete_record",
        "manage_alerts",
        "create_report",
        "get_settings",
        "update_settings",
        "override=true",
        "confirm=true",
    ] {
        assert!(
            instructions.contains(needle),
            "missing instruction: {needle}"
        );
    }

    let names: std::collections::BTreeSet<&str> = m.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names.len(), 47, "tool names must be unique");
    for t in &m.tools {
        let ann = &t.annotations;
        for field in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                ann.get(field).and_then(Value::as_bool).is_some(),
                "{} missing {field}",
                t.name
            );
        }
        if t.name.starts_with("get_") || t.name == "export_data" {
            assert_eq!(ann["readOnlyHint"], true, "{} should be read-only", t.name);
            assert_eq!(ann["destructiveHint"], false, "{}", t.name);
            assert_eq!(ann["idempotentHint"], true, "{}", t.name);
            assert_eq!(ann["openWorldHint"], false, "{}", t.name);
        } else {
            assert_eq!(
                ann["readOnlyHint"], false,
                "{} should be a write tool",
                t.name
            );
        }
    }
    assert_eq!(
        spec::annotations_for("delete_record")["destructiveHint"],
        true
    );
    assert_eq!(
        spec::annotations_for("manage_alerts")["destructiveHint"],
        true
    );
    assert_eq!(spec::annotations_for("sync_data")["openWorldHint"], true);
    assert_eq!(
        spec::annotations_for("create_report")["openWorldHint"],
        true
    );
    assert_eq!(
        spec::annotations_for("create_saved_chart")["openWorldHint"],
        false
    );

    let wrapped: std::collections::BTreeSet<&str> = m
        .tools
        .iter()
        .filter(|t| spec::wraps_result(&t.name))
        .map(|t| t.name.as_str())
        .collect();
    let expected: std::collections::BTreeSet<&str> = [
        "get_hevy_workouts",
        "get_supplements_catalog",
        "get_genetics_snps",
        "get_notes",
        "get_timeline",
        "get_milestones",
        "get_alerts",
    ]
    .into_iter()
    .collect();
    assert_eq!(wrapped, expected);

    let uris: Vec<&str> = m.resources.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(uris, vec!["vitals://profile", "vitals://digest/latest"]);
    assert_eq!(m.prompts[0].name, "weekly_review");
    let prompt_text = m.prompts[0].prompt_text.as_deref().unwrap_or("");
    assert!(prompt_text.contains("get_full_snapshot"));
    assert!(prompt_text.contains("get_trend"));
    assert!(prompt_text.contains("get_alerts"));
}

#[tokio::test]
async fn every_manifest_tool_is_actually_dispatched() {
    let state = test_state().await;
    let m = spec::manifest();
    let mut unhandled = Vec::new();
    for tool in &m.tools {
        let outcome = dispatch(&tool.name, json!({}), &state).await;
        if let ToolOutcome::Error { message, .. } = &outcome {
            if message.contains("is not implemented yet") {
                unhandled.push(tool.name.clone());
            }
        }
    }
    assert!(
        unhandled.is_empty(),
        "manifest tools with no dispatch handler: {unhandled:?}"
    );

    // Unknown tools hit the fallback; the wire server turns them into a
    // tool-result error before dispatch, so this only checks the guard.
    match dispatch("definitely_not_a_tool", json!({}), &state).await {
        ToolOutcome::Error { message, .. } => assert!(message.contains("not implemented")),
        other => panic!("unexpected outcome for unknown tool: {other:?}"),
    }
}
