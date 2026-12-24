//! Reports service — milestones/goals, AI digests, and daily briefs.

use serde_json::{json, Value};
use vitals_core::db::Conn;
use vitals_core::timeutils::today_local;
use vitals_core::{CoreError, CoreResult};
use vitals_notify::channels::Notifier;
use vitals_notify::delivery;
use vitals_proactive::digest_service::WeeklyDigest;
use vitals_proactive::{brief, digest_service, llm};

use crate::milestones_service;
use crate::util;

pub const GOAL_DOMAINS: &[&str] = &[
    "weight",
    "body_comp",
    "glp1",
    "workouts",
    "garmin",
    "labs",
    "skincare",
];

fn format_digest(digest: Option<&WeeklyDigest>) -> Value {
    let Some(d) = digest else {
        return Value::Null;
    };
    let ctx = d.context_json.clone().unwrap_or_else(|| json!({}));
    let period = ctx.get("period").cloned().unwrap_or_else(|| json!({}));
    json!({
        "id": d.id,
        "date": util::date_str(d.date),
        "kind": d.kind,
        "content": d.content,
        "model": d.model,
        "period_start": period.get("start").cloned().unwrap_or(Value::Null),
        "period_end": period.get("end").cloned().unwrap_or(Value::Null),
        "created_at": d.created_at.map(util::datetime_iso),
    })
}

/// Collect everything needed by the Reports dashboard in one round-trip.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    let cards = milestones_service::dashboard_cards(conn).await?;
    let latest_digest = digest_service::latest_digest(conn, "weekly").await?;
    let history = digest_service::list_digests(conn, 12, "weekly").await?;
    let latest_brief = digest_service::latest_digest(conn, "daily_brief").await?;
    let cfg = llm::load_config();

    let active_goals: Vec<Value> = cards
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) == Some("active"))
        .cloned()
        .collect();
    let closed_goals: Vec<Value> = cards
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) != Some("active"))
        .cloned()
        .collect();

    let latest_digest_json = format_digest(latest_digest.as_ref());
    let history_json: Vec<Value> = history
        .iter()
        .map(|item| format_digest(Some(item)))
        .collect();
    let latest_brief_json = format_digest(latest_brief.as_ref());

    Ok(json!({
        "active_goals": active_goals,
        "closed_goals": closed_goals,
        "active_goals_count": active_goals.len(),
        "closed_goals_count": closed_goals.len(),
        "latest_digest": latest_digest_json,
        "digest_history": history_json,
        "digests_count": history_json.len(),
        "latest_brief": latest_brief_json,
        "goal_domains": GOAL_DOMAINS,
        "llm_configured": !cfg.openrouter_api_key.is_empty(),
        "channel_configured": !cfg.telegram_bot_token.is_empty() && !cfg.telegram_chat_id.is_empty(),
        "today": util::date_str(today_local()),
    }))
}

/// Generate a weekly digest on demand.
pub async fn generate_digest(conn: &mut Conn, period_days: i64) -> CoreResult<Value> {
    let cfg = llm::load_config();
    if cfg.openrouter_api_key.is_empty() {
        return Err(CoreError::Validation(vitals_core::i18n::t(
            "reports.digest_not_configured",
            &[],
        )));
    }
    let client = llm::llm_client();
    let row = digest_service::generate_digest(conn, &client, None, period_days, "manual").await?;
    Ok(format_digest(Some(&row)))
}

/// Assemble today's morning brief on demand.
pub async fn build_brief(conn: &mut Conn) -> CoreResult<Value> {
    let client = llm::llm_client();
    let row = brief::generate_brief(conn, &client, None, "manual").await?;
    Ok(format_digest(row.as_ref()))
}

/// Generate today's brief and send it through the notifier.
pub async fn send_test_brief(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
) -> CoreResult<Value> {
    let Some(notifier) = notifier else {
        return Err(CoreError::Validation(
            "telegram_bot_not_configured".to_string(),
        ));
    };
    let client = llm::llm_client();
    let row = brief::generate_brief(conn, &client, None, "manual").await?;
    let Some(row) = row else {
        return Ok(Value::Null);
    };
    let dedupe_key = format!("brief_test:{}", util::date_str(today_local()));
    let notification = delivery::send(
        conn,
        Some(notifier),
        delivery::SendRequest {
            text: row.content.clone(),
            category: delivery::CATEGORY_TEST.to_string(),
            dedupe_key: Some(dedupe_key),
            buttons: None,
            reply_to: None,
            now: None,
            meta: None,
        },
    )
    .await?;
    let brief_json = format_digest(Some(&row));
    let sent = notification.is_some();
    Ok(json!({
        "sent": sent,
        "skipped_reason": if sent { Value::Null } else { json!("already_sent_today") },
        "brief": brief_json,
    }))
}
