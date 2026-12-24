mod common;

use serde_json::{json, Value};
use vitals_core::db::SqlVal;
use vitals_platform::conflict_service;

async fn insert_rule(
    conn: &mut vitals_core::db::Conn,
    code: &str,
    severity: &str,
    category: &str,
    params: Option<Value>,
) -> i64 {
    conn.insert(
        "INSERT INTO conflict_rules \
         (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, \
          params, category, active) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::from(code),
            SqlVal::from("timing_separation"),
            SqlVal::from("supplements"),
            SqlVal::Json(json!({})),
            SqlVal::from("labs"),
            SqlVal::Json(json!({})),
            SqlVal::from(severity),
            SqlVal::from(format!("message {code}")),
            params.map(SqlVal::Json).unwrap_or(SqlVal::NullJson),
            SqlVal::from(category),
            SqlVal::Bool(true),
        ],
    )
    .await
    .expect("rule")
}

#[tokio::test]
async fn collect_preserves_catalog_order_and_accepts_json_hours() {
    let mut env = common::setup().await;
    let first = insert_rule(
        &mut env.conn,
        "z_rule",
        "warn",
        "dermatology",
        Some(json!({"hours": "2"})),
    )
    .await;
    let second = insert_rule(
        &mut env.conn,
        "a_rule",
        "block",
        "absorption",
        Some(json!({"hours": 4})),
    )
    .await;

    let view = conflict_service::collect(&mut env.conn, None, None)
        .await
        .unwrap();
    let ids: Vec<i64> = view["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![first, second], "catalog order, not sorted");
    assert_eq!(view["rules"][0]["hours"], json!("2"));
    assert_eq!(view["rules"][1]["hours"], json!(4));
    // Categories still sort by the presentation order, independent of rule order.
    assert_eq!(
        view["ordered_categories"],
        json!(["absorption", "dermatology"])
    );
}

#[tokio::test]
async fn firing_ids_only_parse_plain_digit_suffix_after_first_colon() {
    let mut env = common::setup().await;
    let rule = insert_rule(&mut env.conn, "r1", "warn", "absorption", None).await;
    // Nested colon is not a plain id (old rsplit_once misread it as `rule`).
    env.conn
        .execute(
            "INSERT INTO system_alerts (domain, severity, message, alert_key) VALUES (?, ?, ?, ?)",
            vec![
                SqlVal::from("labs"),
                SqlVal::from("warn"),
                SqlVal::from("nested"),
                SqlVal::from(format!("conflict:999:{rule}")),
            ],
        )
        .await
        .unwrap();
    assert!(conflict_service::get_firing_rule_ids(&mut env.conn)
        .await
        .unwrap()
        .is_empty());

    // Signed value is not digits either (old i64 parse accepted the `+`).
    env.conn
        .execute(
            "INSERT INTO system_alerts (domain, severity, message, alert_key) VALUES (?, ?, ?, ?)",
            vec![
                SqlVal::from("labs"),
                SqlVal::from("warn"),
                SqlVal::from("signed"),
                SqlVal::from(format!("conflict:+{rule}")),
            ],
        )
        .await
        .unwrap();
    assert!(conflict_service::get_firing_rule_ids(&mut env.conn)
        .await
        .unwrap()
        .is_empty());

    // Leading zeros are digits and parse to the rule id; unrelated prefix is ignored.
    env.conn
        .execute(
            "INSERT INTO system_alerts (domain, severity, message, alert_key) VALUES (?, ?, ?, ?)",
            vec![
                SqlVal::from("labs"),
                SqlVal::from("warn"),
                SqlVal::from("valid"),
                SqlVal::from(format!("conflict:00{rule}")),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        conflict_service::get_firing_rule_ids(&mut env.conn)
            .await
            .unwrap(),
        vec![rule]
    );
}
