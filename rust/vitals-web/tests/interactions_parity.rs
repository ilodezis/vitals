//! REST `/api/v1/interactions` and MCP `get_alerts(view="rules")` must share
//! the same conflict catalog read: order, filters and `alert_key` parsing.

use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::db::SqlVal;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::AppState;
use vitals_web::api::interactions;
use vitals_web::test_support::{get_authed, test_state};

#[allow(clippy::too_many_arguments)]
async fn insert_rule(
    state: &Arc<AppState>,
    code: &str,
    rule_type: &str,
    domain_a: &str,
    domain_b: &str,
    severity: &str,
    category: Option<&str>,
    params: Option<Value>,
) -> i64 {
    let mut conn = state.db.acquire().await.expect("conn");
    let id = conn
        .insert(
            "INSERT INTO conflict_rules \
             (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, \
              message, params, category, active) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::from(code),
                SqlVal::from(rule_type),
                SqlVal::from(domain_a),
                SqlVal::Json(json!({})),
                SqlVal::from(domain_b),
                SqlVal::Json(json!({})),
                SqlVal::from(severity),
                SqlVal::from(format!("message {code}")),
                params.map(SqlVal::Json).unwrap_or(SqlVal::NullJson),
                category.map(SqlVal::from).unwrap_or(SqlVal::NullText),
                SqlVal::Bool(true),
            ],
        )
        .await
        .expect("rule");
    conn.commit().await.expect("commit");
    id
}

async fn insert_alert(state: &Arc<AppState>, key: &str, resolved: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    if resolved {
        conn.execute(
            "INSERT INTO system_alerts (domain, severity, message, alert_key, resolved_at) \
             VALUES (?, ?, ?, ?, ?)",
            vec![
                SqlVal::from("labs"),
                SqlVal::from("warn"),
                SqlVal::from("resolved"),
                SqlVal::from(key),
                SqlVal::DateTime(vitals_core::timeutils::now_local()),
            ],
        )
        .await
        .expect("alert");
    } else {
        conn.execute(
            "INSERT INTO system_alerts (domain, severity, message, alert_key) VALUES (?, ?, ?, ?)",
            vec![
                SqlVal::from("labs"),
                SqlVal::from("warn"),
                SqlVal::from("firing"),
                SqlVal::from(key),
            ],
        )
        .await
        .expect("alert");
    }
    conn.commit().await.expect("commit");
}

async fn mcp_rules(state: &Arc<AppState>, args: Value) -> Vec<Value> {
    match dispatch("get_alerts", args, state).await {
        ToolOutcome::Value(Value::Array(rows)) => rows,
        other => panic!("unexpected get_alerts outcome: {other:?}"),
    }
}

fn app(state: Arc<AppState>) -> Router {
    Router::<Arc<AppState>>::new()
        .nest("/api/v1", interactions::router())
        .with_state(state)
}

#[tokio::test]
async fn rest_and_mcp_rules_agree_on_order_filters_and_firing_keys() {
    let state = test_state().await;
    // Insertion order intentionally differs from (category, code) order.
    let derm = insert_rule(
        &state,
        "z_derm",
        "hard_block",
        "skincare",
        "skincare",
        "block",
        Some("dermatology"),
        None,
    )
    .await;
    let lab = insert_rule(
        &state,
        "a_lab",
        "timing_separation",
        "supplements",
        "labs",
        "warn",
        Some("absorption"),
        Some(json!({"hours": 4})),
    )
    .await;
    let uncategorized = insert_rule(
        &state,
        "m_glp",
        "soft_warn",
        "glp1",
        "nutrition",
        "info",
        None,
        None,
    )
    .await;

    // Valid key (leading zeros parse to the same id).
    insert_alert(&state, &format!("conflict:00{lab}"), false).await;
    // The suffix after the first colon is "+{id}" — not all digits, so it must
    // not mark a rule firing (old strip_prefix + i64 parse accepted the +).
    insert_alert(&state, &format!("conflict:+{derm}"), false).await;
    // Nested colon: id is "999:{id}" (old service rsplit_once would misparse it).
    insert_alert(&state, &format!("conflict:999:{uncategorized}"), false).await;
    // Resolved and unrelated alerts never fire rules.
    insert_alert(&state, &format!("conflict:{derm}"), true).await;
    insert_alert(&state, &format!("other:{derm}"), false).await;

    let router = app(state.clone());
    let (status, rest) = get_authed(&router, &state, "/api/v1/interactions").await;
    assert_eq!(status, 200);
    let rest_rules = rest["rules"].as_array().expect("rest rules");
    let rest_ids: Vec<i64> = rest_rules
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(rest_ids, vec![derm, lab, uncategorized]);
    assert_eq!(rest["firingIds"], json!([lab]));
    assert_eq!(rest["firingCount"], 1);
    assert_eq!(rest_rules[0]["firing"], false);
    assert_eq!(rest_rules[1]["firing"], true);
    assert_eq!(rest_rules[1]["hours"], 4);
    assert_eq!(rest_rules[2]["category"], "other");

    let mcp = mcp_rules(&state, json!({"view": "rules"})).await;
    let mcp_ids: Vec<i64> = mcp.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert_eq!(mcp_ids, rest_ids);
    for (rest_rule, mcp_rule) in rest_rules.iter().zip(mcp.iter()) {
        assert_eq!(
            rest_rule["id"], mcp_rule["id"],
            "same id/order on both surfaces"
        );
        assert_eq!(
            rest_rule["firing"], mcp_rule["firing"],
            "same firing flag for rule {}",
            rest_rule["id"]
        );
        assert_eq!(rest_rule["code"], mcp_rule["code"]);
        assert_eq!(rest_rule["ruleType"], mcp_rule["rule_type"]);
        assert_eq!(rest_rule["domainA"], mcp_rule["domain_a"]);
        assert_eq!(rest_rule["domainB"], mcp_rule["domain_b"]);
        assert_eq!(rest_rule["severity"], mcp_rule["severity"]);
        assert_eq!(rest_rule["message"], mcp_rule["message"]);
        assert_eq!(rest_rule["active"], mcp_rule["active"]);
    }
    let mcp_firing_ids: Vec<i64> = mcp
        .iter()
        .filter(|r| r["firing"] == json!(true))
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(mcp_firing_ids, vec![lab]);
    // MCP rules view keeps the raw params payload untouched.
    let mcp_lab = mcp.iter().find(|r| r["id"] == json!(lab)).unwrap();
    assert_eq!(mcp_lab["params"], json!({"hours": 4}));
}

#[tokio::test]
async fn rest_and_mcp_domain_filter_agree() {
    let state = test_state().await;
    let derm = insert_rule(
        &state,
        "z_derm",
        "hard_block",
        "skincare",
        "skincare",
        "block",
        Some("dermatology"),
        None,
    )
    .await;
    let lab = insert_rule(
        &state,
        "a_lab",
        "timing_separation",
        "supplements",
        "labs",
        "warn",
        Some("absorption"),
        Some(json!({"hours": 2})),
    )
    .await;
    insert_alert(&state, &format!("conflict:{lab}"), false).await;

    let router = app(state.clone());
    let (status, rest) =
        get_authed(&router, &state, "/api/v1/interactions?domain=supplements").await;
    assert_eq!(status, 200);
    let rest_ids: Vec<i64> = rest["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(rest_ids, vec![lab]);

    let mcp = mcp_rules(&state, json!({"view": "rules", "domain": "supplements"})).await;
    let mcp_ids: Vec<i64> = mcp.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert_eq!(mcp_ids, rest_ids);
    assert_eq!(mcp[0]["firing"], json!(true));
    assert_eq!(rest["firingIds"], json!([lab]));

    // Category filter on the MCP view still matches the raw row category.
    let mcp_cat = mcp_rules(&state, json!({"view": "rules", "category": "dermatology"})).await;
    assert_eq!(
        mcp_cat
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![derm]
    );
}
