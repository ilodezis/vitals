//! Reports dashboard, digest generation and brief assembly.
//! Ported from `tests/test_api_reports.py` service-level parts.

mod common;

use jiff::ToSpan;
use serde_json::json;
use vitals_core::timeutils::today_local;
use vitals_platform::reports_service;

#[tokio::test]
async fn collect_is_a_coherent_empty_dashboard() {
    let mut env = common::setup().await;
    std::env::remove_var("VITALS_OPENROUTER_API_KEY");
    std::env::remove_var("VITALS_TELEGRAM_BOT_TOKEN");
    std::env::remove_var("VITALS_TELEGRAM_CHAT_ID");
    let data = reports_service::collect(&mut env.conn).await.unwrap();
    assert_eq!(data["active_goals"], json!([]));
    assert_eq!(data["closed_goals"], json!([]));
    assert_eq!(data["active_goals_count"], 0);
    assert_eq!(data["digests_count"], 0);
    assert!(data["latest_digest"].is_null());
    assert!(data["latest_brief"].is_null());
    assert_eq!(
        data["goal_domains"],
        json!([
            "weight",
            "body_comp",
            "glp1",
            "workouts",
            "garmin",
            "labs",
            "skincare"
        ])
    );
    assert_eq!(data["llm_configured"], false);
    assert_eq!(data["channel_configured"], false);
    assert_eq!(
        data["today"],
        today_local().strftime("%Y-%m-%d").to_string()
    );
}

#[tokio::test]
async fn dashboard_splits_goals_and_formats_digests() {
    let mut env = common::setup().await;
    let day = today_local();
    env.conn
        .execute(
            "INSERT INTO milestones (domain, name, target_value, target_unit, status) VALUES (?, ?, ?, ?, ?)",
            vitals_core::params!["weight", "Дойти до 82", 82.0, "кг", "active"],
        )
        .await
        .unwrap();
    env.conn
        .execute(
            "INSERT INTO milestones (domain, name, status) VALUES (?, ?, ?)",
            vitals_core::params!["weight", "Дойти до 70", "achieved"],
        )
        .await
        .unwrap();
    vitals_proactive::digest_service::insert_weekly_digest(
        &mut env.conn,
        day,
        "manual",
        "weekly",
        "Неделя прошла ровно.",
        Some(&json!({"period": {"start": "2026-12-08", "end": "2026-12-14"}})),
        Some("fake/model"),
    )
    .await
    .unwrap();
    vitals_proactive::digest_service::insert_weekly_digest(
        &mut env.conn,
        day,
        "manual",
        "daily_brief",
        "Утренний бриф.",
        None,
        None,
    )
    .await
    .unwrap();

    let data = reports_service::collect(&mut env.conn).await.unwrap();
    assert_eq!(data["active_goals_count"], 1);
    assert_eq!(data["closed_goals_count"], 1);
    assert_eq!(data["digests_count"], 1);
    assert_eq!(data["latest_digest"]["content"], "Неделя прошла ровно.");
    assert_eq!(data["latest_digest"]["model"], "fake/model");
    assert_eq!(data["latest_digest"]["period_start"], "2026-12-08");
    assert_eq!(data["latest_digest"]["period_end"], "2026-12-14");
    assert!(data["latest_digest"]["created_at"].as_str().is_some());
    assert_eq!(data["latest_brief"]["kind"], "daily_brief");
}

#[tokio::test]
async fn a_digest_without_an_llm_key_says_so_instead_of_failing() {
    let mut env = common::setup().await;
    std::env::remove_var("VITALS_OPENROUTER_API_KEY");
    std::env::set_var("VITALS_ENV_FILE", "C:/nonexistent/.env");
    let err = reports_service::generate_digest(&mut env.conn, 7)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("VITALS_OPENROUTER_API_KEY"),
        "{err}"
    );
}

#[tokio::test]
async fn build_brief_without_an_llm_is_the_numbers_alone() {
    let mut env = common::setup().await;
    std::env::remove_var("VITALS_OPENROUTER_API_KEY");
    std::env::set_var("VITALS_ENV_FILE", "C:/nonexistent/.env");
    common::seed_weight(&mut env.conn, today_local(), 86.4).await;
    let brief = reports_service::build_brief(&mut env.conn)
        .await
        .expect("a missing model must not cost the brief");
    assert!(brief.to_string().contains("86.4"), "{brief:?}");
    let dashboard = reports_service::collect(&mut env.conn).await.unwrap();
    assert_eq!(dashboard["latest_brief"]["kind"], "daily_brief");
}

#[tokio::test]
async fn test_brief_requires_a_notifier() {
    let mut env = common::setup().await;
    let err = reports_service::send_test_brief(&mut env.conn, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("telegram_bot_not_configured"));
}

#[tokio::test]
async fn digest_history_is_capped_at_twelve() {
    let mut env = common::setup().await;
    for i in 0..14 {
        vitals_proactive::digest_service::insert_weekly_digest(
            &mut env.conn,
            today_local() - (7 * (i as i64)).days(),
            "manual",
            "weekly",
            &format!("digest {i}"),
            None,
            None,
        )
        .await
        .unwrap();
    }
    let data = reports_service::collect(&mut env.conn).await.unwrap();
    assert_eq!(data["digests_count"], 12);
    assert_eq!(data["latest_digest"]["content"], "digest 0");
}
