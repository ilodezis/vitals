//! Integration tests for the labs / supplements / genetics MCP tools
//! (`get_labs`, `save_lab`, `get_supplements_catalog`, `save_supplement`,
//! `get_genetics_snps`, `upsert_genetic_variant`).

use serde_json::{json, Value};
use std::sync::Arc;

use vitals_care::supplements_service::{self, SupplementInput};
use vitals_core::alerts_service;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::{now_local, today_local};
use vitals_mcp::tools::{self, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;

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
        mcp_redirect_hosts: vec!["claude.ai".to_string()],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, None, key, enabled)
        .await
        .expect("set module");
    conn.commit().await.expect("commit");
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> ToolOutcome {
    tools::dispatch(name, args, state).await
}

fn value_of(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Value(v) => v,
        other => panic!("expected ToolOutcome::Value, got {other:?}"),
    }
}

fn validation_error(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(validation, "expected a validation error, got {message}");
            message
        }
        other => panic!("expected a validation error, got {other:?}"),
    }
}

fn today_iso() -> String {
    today_local().strftime("%Y-%m-%d").to_string()
}

async fn seed_hard_rule(conn: &mut vitals_core::db::Conn) {
    let now = now_local();
    let _ = conn
        .insert(
            "INSERT INTO conflict_rules \
             (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "hard_block".into(),
                "supplements".into(),
                SqlVal::Json(json!({"key": "potassium", "active": true})),
                "labs".into(),
                SqlVal::Json(json!({"marker": "Калий", "value": {"$gt": 5.0}})),
                "block".into(),
                "Калий в крови высокий на фоне добавки калия".into(),
                true.into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("seed rule");
}

#[tokio::test]
async fn labs_consolidated_read_write_edit_and_routing() {
    let state = test_state().await;

    let created = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "result",
                "marker": "TSH",
                "value": 5.5,
                "on_date": "2026-06-10",
                "unit": "mIU/L",
                "ref_low": 0.4,
                "ref_high": 4.0,
                "lab_name": "Synevo"
            }),
        )
        .await,
    );
    assert_eq!(created["marker"], "TSH");
    assert_eq!(created["value"], 5.5);
    assert_eq!(created["flag"], "high");
    assert_eq!(created["lab_name"], "Synevo");
    assert_eq!(created["source"], "mcp");
    assert_eq!(created["date"], "2026-06-10");
    let obj = created.as_object().unwrap();
    assert!(!obj.contains_key("domain"));
    assert!(!obj.contains_key("created_at"));
    assert!(!obj.contains_key("updated_at"));
    assert!(!obj.contains_key("raw_payload_id"));
    let result_id = created["id"].as_i64().expect("id");

    let _ = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "marker": "Ferritin", "value": 95, "on_date": "2026-05-01"}),
        )
        .await,
    );

    // results view with marker filter / wrapper / computed fields
    let by_marker = value_of(
        call(
            &state,
            "get_labs",
            json!({"view": "results", "marker": "TSH"}),
        )
        .await,
    );
    let rows = by_marker["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], result_id);
    assert_eq!(rows[0]["ref_low"], 0.4);
    assert_eq!(rows[0]["ref_high"], 4.0);
    assert_eq!(rows[0]["flag"], "high");

    let by_range = value_of(
        call(
            &state,
            "get_labs",
            json!({"start_date": "2026-06-01", "end_date": "2026-06-30"}),
        )
        .await,
    );
    assert_eq!(by_range["results"].as_array().unwrap().len(), 1);
    let empty_range = value_of(
        call(
            &state,
            "get_labs",
            json!({"start_date": "2026-07-01", "end_date": "2026-07-31"}),
        )
        .await,
    );
    assert_eq!(empty_range["results"].as_array().unwrap().len(), 0);

    // Ferritin has no range anywhere: computed keys still exist as null.
    let ferritin = value_of(call(&state, "get_labs", json!({"marker": "Ferritin"})).await);
    let ferritin_row = &ferritin["results"][0];
    assert!(ferritin_row.as_object().unwrap().contains_key("ref_low"));
    assert_eq!(ferritin_row["ref_low"], Value::Null);
    assert_eq!(ferritin_row["ref_high"], Value::Null);
    assert!(ferritin_row.as_object().unwrap().contains_key("flag"));

    // Partial edit via record_id.
    let edited = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "record_id": result_id, "value": 5.3}),
        )
        .await,
    );
    assert_eq!(edited["id"], result_id);
    assert_eq!(edited["value"], 5.3);
    assert_eq!(edited["date"], "2026-06-10");
    assert_eq!(edited["lab_name"], "Synevo");
    assert_eq!(edited["unit"], "mIU/L");

    let missing = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "record_id": 9999, "value": 1}),
        )
        .await,
    );
    assert_eq!(missing, json!({"error": "Lab result 9999 not found"}));

    // marker view: catalog + single marker with history
    let markers = value_of(call(&state, "get_labs", json!({"view": "markers"})).await);
    assert!(markers["markers"].as_array().unwrap().len() >= 2);
    let marker = value_of(
        call(
            &state,
            "get_labs",
            json!({"view": "markers", "marker": "TSH"}),
        )
        .await,
    );
    assert_eq!(marker["name"], "TSH");
    assert_eq!(marker["history"].as_array().unwrap().len(), 1);
    assert_eq!(marker["history"][0]["value"], 5.3);
    let missing_marker = value_of(
        call(
            &state,
            "get_labs",
            json!({"view": "markers", "marker": "Nope"}),
        )
        .await,
    );
    assert_eq!(
        missing_marker,
        json!({"error": "No marker 'Nope' in the catalog"})
    );

    // Choice/route errors.
    assert_eq!(
        value_of(call(&state, "get_labs", json!({"view": "bogus"})).await),
        json!({"error": "unknown view 'bogus' — use one of: results, markers"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "get_labs",
                json!({"view": "markers", "start_date": "2026-06-01"}),
            )
            .await
        ),
        json!({"error": "get_labs(view='markers') does not take: start_date"})
    );
    assert_eq!(
        value_of(call(&state, "save_lab", json!({"entry": "bogus"})).await),
        json!({"error": "unknown entry 'bogus' — use one of: result, results, marker"})
    );
    assert_eq!(
        value_of(call(&state, "save_lab", json!({"entry": "result"})).await),
        json!({"error": "save_lab(entry='result') needs: marker, value"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "marker", "marker": "TSH", "record_id": 1}),
            )
            .await
        ),
        json!({"error": "save_lab(entry='marker') does not take record_id"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "results", "results": [], "record_id": 1}),
            )
            .await
        ),
        json!({"error": "save_lab(entry='results') does not take record_id"})
    );
    // Updating a lab result supports `override` because update_result_with_override
    // enforces conflict rules and refreshes alerts.
    let updated_with_override = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "result",
                "record_id": result_id,
                "value": 5.3,
                "override": false
            }),
        )
        .await,
    );
    assert_eq!(updated_with_override["value"], 5.3);
    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "result", "marker": "TSH", "value": 2.0, "category": "x"}),
            )
            .await
        ),
        json!({"error": "save_lab(entry='result') does not take: category"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "marker", "marker": "TSH", "override": false})
            )
            .await
        ),
        json!({"error": "save_lab(entry='marker') does not take: override"})
    );

    // Date parse errors are tool validation errors.
    let msg = validation_error(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "marker": "TSH", "value": 2.0, "on_date": "вчера"}),
        )
        .await,
    );
    assert_eq!(msg, "on_date must be a YYYY-MM-DD date, got 'вчера'");
    let msg = validation_error(call(&state, "get_labs", json!({"start_date": "2026/01/01"})).await);
    assert_eq!(
        msg,
        "start_date must be a YYYY-MM-DD date, got '2026/01/01'"
    );

    // Implausible value is a recoverable error dict.
    let bad = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "marker": "Ferritin", "value": 1e12, "on_date": "2026-06-10"}),
        )
        .await,
    );
    assert!(bad["error"].as_str().unwrap().contains("implausible"));
}

#[tokio::test]
async fn labs_batch_dedupe_conflict_block_and_update_alerts() {
    let state = test_state().await;

    let payload = json!({
        "entry": "results",
        "results": [
            {"marker": "Ferritin", "value": 95, "unit": "ng/mL", "ref_low": 30, "ref_high": 400},
            {"marker": "TSH", "value": 5.5, "unit": "mIU/L", "ref_low": 0.4, "ref_high": 4.0}
        ],
        "on_date": "2026-06-10",
        "lab_name": "Synevo"
    });
    let first = value_of(call(&state, "save_lab", payload.clone()).await);
    assert_eq!(first["created"], 2);
    assert_eq!(first["skipped"], 0);
    let created_rows = first["results"].as_array().unwrap();
    assert_eq!(created_rows.len(), 2);
    let by_marker: std::collections::HashMap<String, &Value> = created_rows
        .iter()
        .map(|r| (r["marker"].as_str().unwrap_or("").to_string(), r))
        .collect();
    assert_eq!(by_marker["TSH"]["flag"], "high");
    assert_eq!(by_marker["Ferritin"]["lab_name"], "Synevo");

    let stored = value_of(
        call(
            &state,
            "get_labs",
            json!({"start_date": "2026-06-10", "end_date": "2026-06-10"}),
        )
        .await,
    );
    assert_eq!(stored["results"].as_array().unwrap().len(), 2);

    // Retrying the exact report is a safe no-op.
    let retry = value_of(call(&state, "save_lab", payload).await);
    assert_eq!(retry, json!({"created": 0, "skipped": 2, "results": []}));

    // Editing recomputes the flag and refreshes alerts.
    let created = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "result",
                "marker": "Ферритин",
                "value": 700,
                "on_date": "2026-07-01",
                "ref_low": 30,
                "ref_high": 400,
                "note": "из отчёта"
            }),
        )
        .await,
    );
    assert_eq!(created["flag"], "critical_high");
    let id = created["id"].as_i64().unwrap();
    let updated = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "record_id": id, "value": 200}),
        )
        .await,
    );
    assert_eq!(updated["value"], 200.0);
    assert_eq!(updated["flag"], "normal");
    assert_eq!(updated["date"], "2026-07-01");
    assert_eq!(updated["note"], "из отчёта");

    let mut conn = state.db.acquire().await.expect("conn");
    let alerts = alerts_service::list_active(&mut conn, Some("labs"))
        .await
        .expect("alerts");
    assert!(!alerts.iter().any(|a| {
        a.str("alert_key").as_deref() == Some("labs.out_of_range")
            && a.str("entity_ref")
                .unwrap_or_default()
                .starts_with("Ферритин:")
    }));
    drop(conn);

    // Implausible edit is a recoverable error.
    let bad = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "record_id": id, "value": 1e12}),
        )
        .await,
    );
    assert!(bad["error"].is_string());

    // Conflict gate on single + batch writes.
    vitals_core::conflict_registrations::register_all_resolvers();
    let mut conn = state.db.acquire().await.expect("conn");
    seed_hard_rule(&mut conn).await;
    let mut input = SupplementInput::new("Калий");
    input.key = Some("potassium".to_string());
    supplements_service::add_supplement(&mut conn, &input)
        .await
        .expect("supplement");
    conn.commit().await.expect("commit");
    drop(conn);

    let blocked = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "result",
                "marker": "Калий",
                "value": 5.5,
                "on_date": "2026-07-01",
                "ref_low": 3.5,
                "ref_high": 5.1
            }),
        )
        .await,
    );
    assert_eq!(blocked["blocked"], true);
    assert!(!blocked["violations"].as_array().unwrap().is_empty());
    assert!(blocked["message"].is_string());
    assert_eq!(
        blocked["hint"],
        "Retry the same call with override=true to save anyway."
    );

    let nothing = value_of(call(&state, "get_labs", json!({"marker": "Калий"})).await);
    assert_eq!(nothing["results"].as_array().unwrap().len(), 0);

    let batch_blocked = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "results",
                "results": [{"marker": "Калий", "value": 5.5, "ref_low": 3.5, "ref_high": 5.1}],
                "on_date": "2026-07-01"
            }),
        )
        .await,
    );
    assert_eq!(batch_blocked["blocked"], true);

    let saved = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "result",
                "marker": "Калий",
                "value": 5.5,
                "on_date": "2026-07-01",
                "ref_low": 3.5,
                "ref_high": 5.1,
                "override": true
            }),
        )
        .await,
    );
    assert_eq!(saved["value"], 5.5);
    assert_eq!(saved["flag"], "high");
}

#[tokio::test]
async fn labs_marker_edit_validation_and_defer() {
    let state = test_state().await;

    let _ = value_of(
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "marker": "TSH", "value": 2.0, "on_date": "2026-06-10"}),
        )
        .await,
    );

    let edited = value_of(
        call(
            &state,
            "save_lab",
            json!({
                "entry": "marker",
                "marker": "TSH",
                "ref_low": 0.5,
                "ref_high": 4.2,
                "category": "hormones",
                "tier": 1,
                "retest_interval_days": 180,
                "defer_until": "2026-12-31",
                "note": "Thyroid"
            }),
        )
        .await,
    );
    assert_eq!(edited["name"], "TSH");
    assert_eq!(edited["tier"], 1);
    assert_eq!(edited["ref_low"], 0.5);
    assert_eq!(edited["ref_high"], 4.2);
    assert_eq!(edited["category"], "hormones");
    assert_eq!(edited["retest_interval_days"], 180);
    assert_eq!(edited["defer_until"], "2026-12-31");
    assert_eq!(edited["note"], "Thyroid");

    let detail = value_of(
        call(
            &state,
            "get_labs",
            json!({"view": "markers", "marker": "TSH"}),
        )
        .await,
    );
    assert_eq!(detail["tier"], 1);
    assert_eq!(detail["defer_until"], "2026-12-31");

    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "marker", "marker": "TSH", "tier": 0}),
            )
            .await
        ),
        json!({"error": "tier must be 1, 2 or 3"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "marker", "marker": "TSH", "retest_interval_days": 0}),
            )
            .await
        ),
        json!({"error": "retest_interval_days must be positive"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "save_lab",
                json!({"entry": "marker", "marker": "Nope", "tier": 2}),
            )
            .await
        ),
        json!({"error": "No marker 'Nope' in the catalog"})
    );
    let msg = validation_error(
        call(
            &state,
            "save_lab",
            json!({"entry": "marker", "marker": "TSH", "defer_until": "вчера"}),
        )
        .await,
    );
    assert_eq!(msg, "defer_until must be a YYYY-MM-DD date, got 'вчера'");
    assert_eq!(
        value_of(call(&state, "save_lab", json!({"entry": "marker", "tier": 2})).await),
        json!({"error": "save_lab(entry='marker') needs: marker"})
    );
}

#[tokio::test]
async fn supplements_catalog_save_toggle_partial_and_periods() {
    let state = test_state().await;
    set_module(&state, "supplements", false).await;

    // Optional module off: writes are refused before validation.
    assert_eq!(
        value_of(call(&state, "save_supplement", json!({"name": "Magnesium"})).await),
        json!({"error": "module 'supplements' is disabled"})
    );
    set_module(&state, "supplements", true).await;

    let added = value_of(
        call(
            &state,
            "save_supplement",
            json!({
                "name": "Magnesium",
                "dose": "200 mg",
                "timing": "вечер",
                "evidence": "A",
                "note": "after meal"
            }),
        )
        .await,
    );
    assert_eq!(added["name"], "Magnesium");
    assert_eq!(added["key"], "magnesium");
    assert_eq!(added["dose"], "200 mg");
    assert_eq!(added["timing"], "вечер");
    assert_eq!(added["evidence"], "A");
    assert_eq!(added["active"], true);
    assert_eq!(added["source"], "mcp");
    assert_eq!(added["note"], "after meal");
    let obj = added.as_object().unwrap();
    assert!(!obj.contains_key("domain"));
    assert!(!obj.contains_key("created_at"));
    assert!(!obj.contains_key("periods"));
    let id = added["id"].as_i64().expect("id");

    // Catalog is a raw list; rows carry periods history.
    let catalog = match call(&state, "get_supplements_catalog", json!({})).await {
        ToolOutcome::Value(v) => v,
        other => panic!("expected list, got {other:?}"),
    };
    let list = catalog.as_array().expect("array");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["source"], "mcp");
    assert_eq!(list[0]["periods"], json!([{"start": today_iso()}]));

    // Active-only edit goes through set_active; stopping closes the period.
    let paused = value_of(
        call(
            &state,
            "save_supplement",
            json!({"record_id": id, "active": false}),
        )
        .await,
    );
    assert_eq!(paused["active"], false);
    let catalog = value_of(call(&state, "get_supplements_catalog", json!({})).await);
    assert_eq!(
        catalog[0]["periods"],
        json!([{"start": today_iso(), "end": today_iso()}])
    );

    // Re-activating the same day reopens that period.
    let resumed = value_of(
        call(
            &state,
            "save_supplement",
            json!({"record_id": id, "active": true}),
        )
        .await,
    );
    assert_eq!(resumed["active"], true);
    let catalog = value_of(call(&state, "get_supplements_catalog", json!({})).await);
    assert_eq!(catalog[0]["periods"], json!([{"start": today_iso()}]));

    // Partial edit keeps untouched fields.
    let updated = value_of(
        call(
            &state,
            "save_supplement",
            json!({"record_id": id, "dose": "400 mg"}),
        )
        .await,
    );
    assert_eq!(updated["name"], "Magnesium");
    assert_eq!(updated["dose"], "400 mg");
    assert_eq!(updated["timing"], "вечер");
    assert_eq!(updated["evidence"], "A");
    assert_eq!(updated["note"], "after meal");
    assert_eq!(updated["active"], true);
    assert_eq!(updated["source"], "mcp");

    let renamed = value_of(
        call(
            &state,
            "save_supplement",
            json!({"record_id": id, "name": "Magnesium citrate"}),
        )
        .await,
    );
    assert_eq!(renamed["name"], "Magnesium citrate");
    assert_eq!(renamed["dose"], "400 mg");
    assert_eq!(renamed["note"], "after meal");

    // Validation errors.
    assert_eq!(
        value_of(call(&state, "save_supplement", json!({})).await),
        json!({"error": "save_supplement needs: name"})
    );
    let bad_evidence = value_of(
        call(
            &state,
            "save_supplement",
            json!({"name": "Zinc", "evidence": "Z"}),
        )
        .await,
    );
    assert!(bad_evidence["error"]
        .as_str()
        .unwrap()
        .contains("evidence must be one of A, B, C"));
    assert_eq!(
        value_of(
            call(
                &state,
                "save_supplement",
                json!({"record_id": 999, "active": true}),
            )
            .await
        ),
        json!({"error": "Supplement 999 not found"})
    );
    assert_eq!(
        value_of(
            call(
                &state,
                "save_supplement",
                json!({"record_id": 999, "dose": "1 mg"}),
            )
            .await
        ),
        json!({"error": "Supplement 999 not found"})
    );

    // Inferred periods surface in the catalog.
    let mut conn = state.db.acquire().await.expect("conn");
    let mut input = SupplementInput::new("Omega-3");
    input.key = Some("omega_3".to_string());
    input.source = "inferred".to_string();
    supplements_service::add_supplement(&mut conn, &input)
        .await
        .expect("add omega");
    conn.commit().await.expect("commit");
    drop(conn);
    let catalog = value_of(call(&state, "get_supplements_catalog", json!({})).await);
    let array = catalog.as_array().unwrap();
    let omega = array
        .iter()
        .find(|r| r["key"] == "omega_3")
        .expect("omega row");
    assert_eq!(
        omega["periods"],
        json!([{"start": today_iso(), "inferred": true}])
    );
}

#[tokio::test]
async fn supplements_conflict_block_and_override() {
    let state = test_state().await;
    set_module(&state, "supplements", true).await;
    vitals_core::conflict_registrations::register_all_resolvers();
    let mut conn = state.db.acquire().await.expect("conn");
    vitals_core::conflict_catalog::sync_catalog(&mut conn)
        .await
        .expect("sync catalog");
    conn.commit().await.expect("commit");
    drop(conn);

    let warfarin = value_of(
        call(
            &state,
            "save_supplement",
            json!({"name": "Warfarin", "key": "warfarin", "active": true}),
        )
        .await,
    );
    assert_eq!(warfarin["active"], true);

    let blocked = value_of(
        call(
            &state,
            "save_supplement",
            json!({"name": "Ginkgo", "key": "ginkgo_biloba", "active": true}),
        )
        .await,
    );
    assert_eq!(blocked["blocked"], true);
    assert!(!blocked["violations"].as_array().unwrap().is_empty());
    assert!(blocked["message"].is_string());
    assert_eq!(
        blocked["hint"],
        "Retry the same call with override=true to save anyway."
    );

    let saved = value_of(
        call(
            &state,
            "save_supplement",
            json!({"name": "Ginkgo", "key": "ginkgo_biloba", "active": true, "override": true}),
        )
        .await,
    );
    assert_eq!(saved["active"], true);
    assert_eq!(saved["key"], "ginkgo_biloba");
}

#[tokio::test]
async fn genetics_tools_filters_upsert_preserves_genotype_and_gate() {
    let state = test_state().await;
    set_module(&state, "genetics", false).await;

    // Optional module off: write refused.
    assert_eq!(
        value_of(
            call(
                &state,
                "upsert_genetic_variant",
                json!({"gene": "MTHFR", "rsid": "rs1801133"}),
            )
            .await
        ),
        json!({"error": "module 'genetics' is disabled"})
    );
    set_module(&state, "genetics", true).await;

    let first = value_of(
        call(
            &state,
            "upsert_genetic_variant",
            json!({
                "gene": "MTHFR",
                "rsid": "rs1801133",
                "genotype": "TT",
                "marker": "mthfr_c677t_tt"
            }),
        )
        .await,
    );
    assert_eq!(first["gene"], "MTHFR");
    assert_eq!(first["rsid"], "rs1801133");
    assert_eq!(first["genotype"], "TT");
    assert_eq!(first["marker"], "mthfr_c677t_tt");
    assert_eq!(first["source"], "mcp");
    let first_id = first["id"].as_i64().expect("id");
    let ser = first.as_object().unwrap();
    assert!(!ser.contains_key("domain"));
    assert!(!ser.contains_key("created_at"));
    assert!(!ser.contains_key("impact"));

    // Second call carrying only an interpretation preserves genotype and marker.
    let second = value_of(
        call(
            &state,
            "upsert_genetic_variant",
            json!({
                "gene": "MTHFR",
                "rsid": "rs1801133",
                "interpretation": "сниженная активность фермента"
            }),
        )
        .await,
    );
    assert_eq!(second["id"], first_id);
    assert_eq!(second["genotype"], "TT");
    assert_eq!(second["marker"], "mthfr_c677t_tt");
    assert_eq!(second["interpretation"], "сниженная активность фермента");

    let _ = value_of(
        call(
            &state,
            "upsert_genetic_variant",
            json!({"gene": "COMT", "rsid": "rs4680", "genotype": "AA"}),
        )
        .await,
    );

    let by_rsid = match call(&state, "get_genetics_snps", json!({"rsid": "RS1801133"})).await {
        ToolOutcome::Value(v) => v,
        other => panic!("expected list, got {other:?}"),
    };
    assert_eq!(by_rsid.as_array().unwrap().len(), 1);
    assert_eq!(by_rsid[0]["rsid"], "rs1801133");

    let by_gene = value_of(call(&state, "get_genetics_snps", json!({"gene": "comt"})).await);
    assert_eq!(by_gene.as_array().unwrap().len(), 1);
    assert_eq!(by_gene[0]["gene"], "COMT");

    let none = value_of(call(&state, "get_genetics_snps", json!({"rsid": "rs000000"})).await);
    assert_eq!(none, json!([]));

    let all = value_of(call(&state, "get_genetics_snps", json!({})).await);
    let genes: Vec<&str> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["gene"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(genes, vec!["COMT", "MTHFR"]);

    let limited = value_of(call(&state, "get_genetics_snps", json!({"limit": 1})).await);
    assert_eq!(limited.as_array().unwrap().len(), 1);
    assert_eq!(limited[0]["gene"], "COMT");

    let msg =
        validation_error(call(&state, "upsert_genetic_variant", json!({"gene": "COMT"})).await);
    assert_eq!(msg, "rsid: Field required");
}

#[tokio::test]
async fn stored_alert_text_is_in_the_owner_language() {
    let state = test_state().await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        vitals_settings::language_service::set_language(&mut conn, "ru", None)
            .await
            .expect("language");
        conn.commit().await.expect("commit");
    }
    vitals_core::i18n::with_lang("en".to_string(), async {
        call(
            &state,
            "save_lab",
            json!({"entry": "result", "marker": "TSH", "value": 5.5, "on_date": "2026-06-10",
                   "ref_low": 0.4, "ref_high": 4.0}),
        )
        .await;
    })
    .await;
    let mut conn = state.db.acquire().await.expect("conn");
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("labs"))
        .await
        .expect("alerts");
    let message = alerts[0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("вне нормы"), "{message}");
}
