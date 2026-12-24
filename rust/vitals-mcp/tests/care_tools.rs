//! Dispatch tests for the MCP skincare tools (`get_skincare`, `save_skincare`).

use jiff::civil::Date;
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
        conn.execute("DELETE FROM skincare_products", vec![])
            .await
            .expect("clear seeded skincare products");
        conn.commit().await.expect("commit setup");
        vitals_core::conflict_registrations::register_all_resolvers();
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
        mcp_redirect_hosts: vec![],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> ToolOutcome {
    dispatch(name, args, state).await
}

fn value_of(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Value(v) => v,
        ToolOutcome::Blocks(_) => panic!("unexpected blocks outcome"),
        ToolOutcome::Error {
            message,
            validation,
        } => panic!("unexpected error outcome: {message} (validation={validation})"),
    }
}

fn validation_error(outcome: ToolOutcome) -> (String, bool) {
    match outcome {
        ToolOutcome::Error {
            message,
            validation,
        } => (message, validation),
        ToolOutcome::Value(v) => panic!("expected validation error, got value {v}"),
        ToolOutcome::Blocks(_) => panic!("expected validation error, got blocks"),
    }
}

async fn seed_rule(state: &Arc<AppState>, condition_a: Value, condition_b: Value) -> i64 {
    let mut conn = state.db.acquire().await.expect("conn");
    let now = now_local();
    let id = conn
        .insert(
            "INSERT INTO conflict_rules \
             (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "hard_block".into(),
                "skincare".into(),
                SqlVal::Json(condition_a),
                "skincare".into(),
                SqlVal::Json(condition_b),
                "block".into(),
                "Ретиноид и пилинг в один вечер.".into(),
                true.into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("seed rule");
    conn.commit().await.expect("commit rule");
    id
}

fn wed() -> Date {
    Date::new(2026, 10, 21).expect("valid date")
}

#[tokio::test]
async fn routine_lists_catalog_days_and_flags() {
    let state = test_state().await;

    let added = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Дифферин 0,1%",
                "type": "Ретиноид",
                "default_time": "evening",
                "schedule_days": [3, 1, 3],
                "active_flag": "retinoid",
            }),
        )
        .await,
    );
    assert!(added["id"].as_i64().is_some());
    assert_eq!(added["schedule_days"], json!([1, 3]));
    assert_eq!(added["active_flag"], "retinoid");
    assert_eq!(added["active"], true);
    assert!(added.get("active_ingredient").is_none());
    assert!(added.get("domain").is_none());
    assert!(added.get("created_at").is_none());

    let routine = value_of(
        call(
            &state,
            "get_skincare",
            json!({
                "view": "routine",
                "start_date": wed().strftime("%Y-%m-%d").to_string(),
                "end_date": wed().strftime("%Y-%m-%d").to_string(),
            }),
        )
        .await,
    );
    assert_eq!(
        routine["today"].as_str().map(str::len),
        Some(10),
        "today is an ISO date"
    );
    assert_eq!(routine["products"].as_array().map(Vec::len), Some(1));
    assert_eq!(routine["products"][0]["name"], "Дифферин 0,1%");
    let day = &routine["days"][0];
    assert_eq!(day["date"], "2026-10-21");
    assert_eq!(day["evening"][0]["name"], "Дифферин 0,1%");
    assert_eq!(day["morning"], json!([]));
    assert!(routine["flags"]
        .as_array()
        .expect("flags")
        .iter()
        .any(|f| f == "retinoid"));

    let daily = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Крем",
                "type": "Крем",
                "default_time": "both",
            }),
        )
        .await,
    );
    assert_eq!(daily["schedule_days"], json!([0, 1, 2, 3, 4, 5, 6]));

    // Validation errors are recoverable dicts.
    let bad_time = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "X", "type": "Y", "default_time": "noon"}),
        )
        .await,
    );
    assert!(bad_time["error"]
        .as_str()
        .unwrap_or("")
        .contains("default_time"));
    let bad_day = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "X", "type": "Y", "schedule_days": [7]}),
        )
        .await,
    );
    assert!(bad_day["error"]
        .as_str()
        .unwrap_or("")
        .contains("schedule_days"));
    let bad_flag = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "X", "type": "Y", "active_flag": "adapalene"}),
        )
        .await,
    );
    assert!(bad_flag["error"]
        .as_str()
        .unwrap_or("")
        .contains("active_flag"));
    let blank = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "  ", "type": "Y"}),
        )
        .await,
    );
    assert!(blank["error"]
        .as_str()
        .unwrap_or("")
        .contains("name and type"));
    let bad_step = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "X", "type": "Y", "step": 100}),
        )
        .await,
    );
    assert!(bad_step["error"].as_str().unwrap_or("").contains("step"));
}

#[tokio::test]
async fn consolidated_routing_errors_are_exact() {
    let state = test_state().await;

    let unknown_view = value_of(call(&state, "get_skincare", json!({"view": "bogus"})).await);
    assert_eq!(
        unknown_view,
        json!({"error": "unknown view 'bogus' — use one of: routine, history"})
    );

    let routine_limit = value_of(
        call(
            &state,
            "get_skincare",
            json!({"view": "routine", "limit": 5}),
        )
        .await,
    );
    assert_eq!(
        routine_limit,
        json!({"error": "get_skincare(view='routine') does not take: limit"})
    );

    let unknown_entry = value_of(call(&state, "save_skincare", json!({"entry": "bogus"})).await);
    assert_eq!(
        unknown_entry,
        json!({
            "error": "unknown entry 'bogus' — use one of: product, check, note, observation"
        })
    );

    let check_needs = value_of(call(&state, "save_skincare", json!({})).await);
    assert_eq!(
        check_needs,
        json!({"error": "save_skincare(entry='check') needs: slot"})
    );

    let check_unused = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "check", "slot": "morning", "note": "x"}),
        )
        .await,
    );
    assert_eq!(
        check_unused,
        json!({"error": "save_skincare(entry='check') does not take: note"})
    );

    let note_needs = value_of(call(&state, "save_skincare", json!({"entry": "note"})).await);
    assert_eq!(
        note_needs,
        json!({"error": "save_skincare(entry='note') needs: slot, text"})
    );

    let product_needs = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "X"}),
        )
        .await,
    );
    assert_eq!(
        product_needs,
        json!({"error": "save_skincare(entry='product') needs: type"})
    );

    let product_unused = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "name": "X", "type": "Y", "clear": ["step"]}),
        )
        .await,
    );
    assert_eq!(
        product_unused,
        json!({"error": "save_skincare(entry='product') does not take: clear"})
    );
}

#[tokio::test]
async fn update_merges_and_clears_fields() {
    let state = test_state().await;

    let p = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Базирон",
                "type": "Гель",
                "default_time": "morning",
                "schedule_days": [1, 2],
                "active_flag": "benzoyl_peroxide",
                "active_ingredient": "BPO 5%",
                "step": 2,
                "usage_instructions": "Тонким слоем",
            }),
        )
        .await,
    );
    let pid = p["id"].as_i64().expect("id");

    let off = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "product_id": pid, "active": false}),
        )
        .await,
    );
    assert_eq!(off["active"], false);
    assert_eq!(off["schedule_days"], json!([1, 2]));
    assert_eq!(off["active_flag"], "benzoyl_peroxide");
    assert_eq!(off["active_ingredient"], "BPO 5%");
    assert_eq!(off["step"], 2);
    assert_eq!(off["name"], "Базирон");

    let moved = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "product_id": pid,
                "step": 4,
                "usage_morning": "На влажную кожу",
            }),
        )
        .await,
    );
    assert_eq!(moved["step"], 4);
    assert_eq!(moved["usage_instructions"], "Тонким слоем");
    assert_eq!(moved["usage_morning"], "На влажную кожу");

    let cleared = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "product_id": pid,
                "clear": ["active_flag", "active_ingredient", "usage_morning", "step"],
            }),
        )
        .await,
    );
    assert_eq!(cleared["name"], "Базирон");
    assert!(cleared.get("active_flag").is_none());
    assert!(cleared.get("active_ingredient").is_none());
    assert!(cleared.get("usage_morning").is_none());
    assert!(cleared.get("step").is_none());
    assert_eq!(cleared["usage_instructions"], "Тонким слоем");
    assert_eq!(cleared["default_time"], "morning");

    let bad_clear = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "product_id": pid, "clear": ["name"]}),
        )
        .await,
    );
    assert_eq!(
        bad_clear["error"],
        "cannot clear ['name'] — clearable: active_ingredient, description, \
         usage_instructions, usage_morning, usage_evening, step, active_flag"
    );

    let missing = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "product_id": 9999, "name": "x"}),
        )
        .await,
    );
    assert_eq!(missing["error"], "Skincare product 9999 not found");

    let bad_step = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "product", "product_id": pid, "step": 0}),
        )
        .await,
    );
    assert!(bad_step["error"].as_str().unwrap_or("").contains("step"));
}

#[tokio::test]
async fn checks_notes_observations_history_and_conflicts() {
    let state = test_state().await;
    let wed_iso = wed().strftime("%Y-%m-%d").to_string();

    let ret = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Ретиноид",
                "type": "x",
                "schedule_days": [3],
                "active_flag": "retinoid",
            }),
        )
        .await,
    )["id"]
        .as_i64()
        .expect("ret id");
    let peel = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Пилинг",
                "type": "x",
                "schedule_days": [3],
                "active_flag": "peel",
            }),
        )
        .await,
    )["id"]
        .as_i64()
        .expect("peel id");

    let ticked = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "evening",
                "product_id": ret,
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(ticked["date"], wed_iso);
    let ret_item = ticked["evening"]
        .as_array()
        .expect("evening")
        .iter()
        .find(|i| i["product_id"] == ret)
        .expect("retinoid in plan");
    assert_eq!(ret_item["done"], true);
    assert_eq!(ret_item["planned"], true);
    assert!(ticked.get("warnings").is_none());

    let history = value_of(
        call(
            &state,
            "get_skincare",
            json!({
                "view": "history",
                "start_date": wed_iso,
                "end_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(history["checks"][0]["product_name"], "Ретиноид");
    assert_eq!(history["checks"][0]["source"], "mcp");
    assert_eq!(history["day_flags"][0]["retinoid"], true);
    assert!(history["checks"][0].get("domain").is_none());
    assert!(history["checks"][0].get("created_at").is_none());
    assert!(history["checks"][0].get("updated_at").is_none());

    let undone = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "evening",
                "product_id": ret,
                "done": false,
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    let undone_item = undone["evening"]
        .as_array()
        .expect("evening")
        .iter()
        .find(|i| i["product_id"] == ret)
        .expect("retinoid in plan");
    assert_eq!(undone_item["done"], false);
    let history = value_of(
        call(
            &state,
            "get_skincare",
            json!({
                "view": "history",
                "start_date": wed_iso,
                "end_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(history["checks"], json!([]));
    assert_eq!(history["day_flags"], json!([]));

    // Whole-slot tick and refusal to untick the whole slot.
    let _cream = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Крем",
                "type": "x",
                "default_time": "morning",
                "schedule_days": [3],
            }),
        )
        .await,
    );
    let completed = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "check", "slot": "morning", "on_date": wed_iso}),
        )
        .await,
    );
    let morning = completed["morning"].as_array().expect("morning");
    assert_eq!(morning.len(), 1);
    assert_eq!(morning[0]["done"], true);
    let refused = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "morning",
                "done": false,
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    assert!(refused["error"]
        .as_str()
        .unwrap_or("")
        .contains("product_id"));
    let bad_slot = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "check", "slot": "noon"}),
        )
        .await,
    );
    assert!(bad_slot["error"].as_str().unwrap_or("").contains("slot"));
    let missing_product = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "check", "slot": "morning", "product_id": 9999}),
        )
        .await,
    );
    assert_eq!(missing_product["error"], "Skincare product 9999 not found");

    // Notes on a day.
    let noted = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "note",
                "slot": "evening",
                "text": "Щёки раздражены — ретиноид только на лоб",
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(noted["date"], wed_iso);
    assert_eq!(
        noted["notes"]["evening"],
        "Щёки раздражены — ретиноид только на лоб"
    );
    let routine = value_of(
        call(
            &state,
            "get_skincare",
            json!({
                "view": "routine",
                "start_date": wed_iso,
                "end_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(
        routine["days"][0]["notes"]["evening"],
        "Щёки раздражены — ретиноид только на лоб"
    );
    let removed = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "note",
                "slot": "evening",
                "text": "",
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(removed["notes"], json!({}));
    let note_bad_slot = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "note", "slot": "noon", "text": "x"}),
        )
        .await,
    );
    assert!(note_bad_slot["error"]
        .as_str()
        .unwrap_or("")
        .contains("slot"));
    let long_text = "x".repeat(501);
    let note_too_long = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "note", "slot": "evening", "text": long_text}),
        )
        .await,
    );
    assert!(note_too_long["error"]
        .as_str()
        .unwrap_or("")
        .contains("at most"));

    // Observation.
    let obs = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "observation",
                "on_date": "2026-07-03",
                "inflammation": 2,
                "pih": 1,
                "zone": "cheeks",
            }),
        )
        .await,
    );
    assert_eq!(obs["inflammation"], 2);
    assert_eq!(obs["zone"], "cheeks");
    assert_eq!(obs["source"], "manual");
    assert_eq!(obs["date"], "2026-07-03");
    assert!(obs.get("created_at").is_none());

    // Blocking conflict -> blocked payload, override saves and attaches warnings.
    seed_rule(&state, json!({"retinoid": true}), json!({"peel": true})).await;
    value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "evening",
                "product_id": ret,
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    let blocked = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "evening",
                "product_id": peel,
                "on_date": wed_iso,
            }),
        )
        .await,
    );
    assert_eq!(blocked["blocked"], true);
    assert!(!blocked["violations"]
        .as_array()
        .expect("violations")
        .is_empty());
    assert!(blocked["hint"].as_str().unwrap_or("").contains("override"));

    let saved = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "evening",
                "product_id": peel,
                "on_date": wed_iso,
                "override": true,
            }),
        )
        .await,
    );
    let done_names: Vec<&str> = saved["evening"]
        .as_array()
        .expect("evening")
        .iter()
        .filter(|i| i["done"] == true)
        .filter_map(|i| i["name"].as_str())
        .collect();
    assert!(done_names.contains(&"Ретиноид"));
    assert!(done_names.contains(&"Пилинг"));
    assert!(!saved["warnings"].as_array().expect("warnings").is_empty());

    // Range errors.
    let too_wide = value_of(
        call(
            &state,
            "get_skincare",
            json!({"view": "routine", "start_date": "2026-01-01", "end_date": "2026-03-01"}),
        )
        .await,
    );
    assert!(too_wide["error"].as_str().unwrap_or("").contains("31 days"));
    let backwards = value_of(
        call(
            &state,
            "get_skincare",
            json!({"view": "routine", "start_date": "2026-03-02", "end_date": "2026-03-01"}),
        )
        .await,
    );
    assert!(backwards["error"].as_str().unwrap_or("").contains("before"));
}

#[tokio::test]
async fn malformed_dates_are_validation_errors() {
    let state = test_state().await;

    let (message, validation) = validation_error(
        call(
            &state,
            "save_skincare",
            json!({"entry": "observation", "on_date": "2026/07/03"}),
        )
        .await,
    );
    assert!(validation);
    assert_eq!(
        message,
        "on_date must be a YYYY-MM-DD date, got '2026/07/03'"
    );

    let (message, validation) = validation_error(
        call(
            &state,
            "get_skincare",
            json!({"view": "history", "start_date": "01.07.2026"}),
        )
        .await,
    );
    assert!(validation);
    assert_eq!(
        message,
        "start_date must be a YYYY-MM-DD date, got '01.07.2026'"
    );

    let (message, validation) = validation_error(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "check",
                "slot": "evening",
                "on_date": "not-a-date",
            }),
        )
        .await,
    );
    assert!(validation);
    assert_eq!(
        message,
        "on_date must be a YYYY-MM-DD date, got 'not-a-date'"
    );
}

#[tokio::test]
async fn save_is_gated_while_get_stays_callable() {
    let state = test_state().await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        modules_service::set_module_enabled(&mut conn, Some(&state.redis), "skincare", false)
            .await
            .expect("disable module");
        conn.commit().await.expect("commit disable");
    }

    let refused = value_of(
        call(
            &state,
            "save_skincare",
            json!({"entry": "check", "slot": "evening"}),
        )
        .await,
    );
    assert_eq!(refused, json!({"error": "module 'skincare' is disabled"}));
    // Gate runs before action validation.
    let refused_unknown = value_of(call(&state, "save_skincare", json!({"entry": "bogus"})).await);
    assert_eq!(
        refused_unknown,
        json!({"error": "module 'skincare' is disabled"})
    );

    let routine = value_of(call(&state, "get_skincare", json!({})).await);
    assert!(routine.get("products").is_some());
    assert!(routine.get("days").is_some());
    assert!(routine.get("today").is_some());

    {
        let mut conn = state.db.acquire().await.expect("conn");
        modules_service::set_module_enabled(&mut conn, Some(&state.redis), "skincare", true)
            .await
            .expect("enable module");
        conn.commit().await.expect("commit enable");
    }
    let saved = value_of(
        call(
            &state,
            "save_skincare",
            json!({
                "entry": "product",
                "name": "Крем",
                "type": "Крем",
            }),
        )
        .await,
    );
    assert!(saved["id"].as_i64().is_some());
}
