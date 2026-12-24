//! The skincare routine in Telegram — what is due this morning / tonight,
//! ticked off right under the message.
//!
//! Ported from `vitals/services/proactive/skincare.py`.

use jiff::civil::{Date, DateTime};
use serde_json::Value;

use vitals_care::skincare_service;
use vitals_core::db::{Conn, Db, DbRowHelpers};
use vitals_core::enums::Source;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::params;
use vitals_core::timeutils::now_local;
use vitals_notify::channels::{build_notifier, Notifier};
use vitals_notify::delivery::{self, Notification, SendRequest, CATEGORY_SKINCARE};
use vitals_runtime::RedisHandle;
use vitals_settings::{modules_service, prefs};

use crate::llm::load_config;

pub const CB_PREFIX: &str = "sk:";
pub const CB_ALL: &str = "all";
pub const MODULE_KEY: &str = "skincare";

pub const TITLES_MORNING: &str = "☀️ Утренний уход";
pub const TITLES_EVENING: &str = "🌙 Вечерний уход";
const WEEKDAYS: &[&str] = &["пн", "вт", "ср", "чт", "пт", "сб", "вс"];
pub const MARK_DONE: &str = "✅";
pub const MARK_OPEN: &str = "⬜";
pub const NOTE_MARK: &str = "💬";
pub const DONE_SUFFIX: &str = "— готово ✅";
pub const ALL_BUTTON: &str = "Всё сделал";
const TOAST_MAX: usize = 200;

fn title_for(slot: &str) -> &'static str {
    match slot {
        skincare_service::SLOT_MORNING => TITLES_MORNING,
        skincare_service::SLOT_EVENING => TITLES_EVENING,
        _ => "",
    }
}

pub fn dedupe_key(on_date: Date, slot: &str) -> String {
    format!("skincare:{}:{slot}", on_date.strftime("%Y-%m-%d"))
}

pub fn render(
    on_date: Date,
    slot: &str,
    items: &[Value],
    note: Option<&str>,
) -> (String, Vec<(String, String)>) {
    let weekday = WEEKDAYS[on_date.weekday().to_monday_zero_offset() as usize];
    let header = format!(
        "{} · {} {}",
        title_for(slot),
        weekday,
        on_date.strftime("%d.%m")
    );
    let open_items: Vec<&Value> = items
        .iter()
        .filter(|item| !item.get("done").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    if !items.is_empty() && open_items.is_empty() {
        return (format!("{header} {DONE_SUFFIX}"), Vec::new());
    }

    let mut lines = vec![header];
    if let Some(note) = note.filter(|n| !n.is_empty()) {
        lines.push(format!("{NOTE_MARK} {note}"));
    }
    let how: Vec<String> = open_items
        .iter()
        .filter_map(|item| {
            let how = item.get("how").and_then(Value::as_str)?;
            if how.is_empty() {
                return None;
            }
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            Some(format!("{name} — {how}"))
        })
        .collect();
    if !how.is_empty() {
        lines.push(String::new());
        lines.extend(how);
    }

    let mut buttons: Vec<(String, String)> = Vec::new();
    for item in items {
        let Some(product_id) = item.get("product_id").and_then(Value::as_i64) else {
            continue;
        };
        let done = item.get("done").and_then(Value::as_bool).unwrap_or(false);
        let mark = if done { MARK_DONE } else { MARK_OPEN };
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        buttons.push((
            format!("{mark} {name}"),
            format!(
                "{CB_PREFIX}{}:{}:{}",
                on_date.strftime("%Y-%m-%d"),
                slot,
                product_id
            ),
        ));
    }
    if open_items.len() > 1 {
        buttons.push((
            ALL_BUTTON.to_string(),
            format!(
                "{CB_PREFIX}{}:{}:{CB_ALL}",
                on_date.strftime("%Y-%m-%d"),
                slot
            ),
        ));
    }
    (lines.join("\n"), buttons)
}

fn render_plan(on_date: Date, slot: &str, plan: &Value) -> (String, Vec<(String, String)>) {
    let items = plan
        .get(slot)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let note = plan
        .get("notes")
        .and_then(|n| n.get(slot))
        .and_then(Value::as_str);
    render(on_date, slot, &items, note)
}

pub async fn reminders_on(conn: &mut Conn) -> bool {
    let modules = modules_service::get_enabled_modules(conn, None).await;
    if !modules.get(MODULE_KEY).copied().unwrap_or(false) {
        return false;
    }
    let settings = prefs::get_prefs(conn)
        .await
        .unwrap_or_else(|_| prefs::defaults());
    settings
        .get("nudges")
        .and_then(|n| n.get(prefs::CATEGORY_SKINCARE))
        .map(crate::util::truthy)
        .unwrap_or(true)
}

pub async fn send_slot(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    slot: &str,
    now: Option<DateTime>,
) -> CoreResult<Option<Notification>> {
    if notifier.is_none() || !reminders_on(conn).await {
        return Ok(None);
    }
    let now = now.unwrap_or_else(now_local);
    let on_date = prefs::routine_today(conn, Some(now)).await?;
    let plan = skincare_service::plan_for(conn, on_date).await?;
    let items = plan
        .get(slot)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !items
        .iter()
        .any(|item| !item.get("done").and_then(Value::as_bool).unwrap_or(false))
    {
        return Ok(None);
    }
    let (text, buttons) = render_plan(on_date, slot, &plan);
    delivery::send(
        conn,
        notifier,
        SendRequest::new(text, CATEGORY_SKINCARE)
            .dedupe_key(dedupe_key(on_date, slot))
            .buttons(buttons)
            .now(now),
    )
    .await
}

// ── Taps ─────────────────────────────────────────────────────────────────────

pub fn parse(data: &str) -> Option<(Date, String, Option<i64>)> {
    let parts: Vec<&str> = data.splitn(4, ':').collect();
    if parts.len() != 4 {
        return None;
    }
    let iso_date = parts[1];
    let slot = parts[2];
    let target = parts[3];
    let on_date = Date::strptime("%Y-%m-%d", iso_date).ok()?;
    if !skincare_service::SLOTS.contains(&slot) {
        return None;
    }
    if target == CB_ALL {
        return Some((on_date, slot.to_string(), None));
    }
    let product_id = target.parse::<i64>().ok()?;
    Some((on_date, slot.to_string(), Some(product_id)))
}

pub async fn apply_tap(conn: &mut Conn, data: &str) -> CoreResult<Option<(Date, String, String)>> {
    let Some((on_date, slot, product_id)) = parse(data) else {
        tracing::warn!(%data, "unparseable skincare payload");
        return Ok(None);
    };
    let source = Source::Telegram.as_str();
    let mut toast;
    let violations;
    if product_id.is_none() {
        violations = skincare_service::complete_slot(conn, on_date, &slot, true, source).await?;
        toast = "Отмечено всё".to_string();
    } else {
        let product_id = product_id.unwrap_or(0);
        let plan = skincare_service::plan_for(conn, on_date).await?;
        let done = plan
            .get(&slot)
            .and_then(Value::as_array)
            .map(|items| {
                items.iter().any(|i| {
                    i.get("product_id").and_then(Value::as_i64) == Some(product_id)
                        && i.get("done").and_then(Value::as_bool).unwrap_or(false)
                })
            })
            .unwrap_or(false);
        violations = match skincare_service::set_check(
            conn, on_date, product_id, &slot, !done, true, source,
        )
        .await
        {
            Ok(v) => v,
            Err(CoreError::NotFound(_)) => {
                tracing::info!(%data, "tap on a product that no longer exists");
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        toast = if done {
            "Снял отметку".to_string()
        } else {
            "Отмечено".to_string()
        };
    }
    if let Some(first) = violations.first() {
        toast = format!("{toast}. ⚠ {}", first.message);
    }
    let toast: String = toast.chars().take(TOAST_MAX).collect();
    Ok(Some((on_date, slot, toast)))
}

pub async fn redraw(
    conn: &mut Conn,
    notifier: &dyn Notifier,
    message_id: &str,
    on_date: Date,
    slot: &str,
) {
    let plan = match skincare_service::plan_for(conn, on_date).await {
        Ok(plan) => plan,
        Err(err) => {
            tracing::warn!(error = %err, "could not load skincare plan for redraw");
            return;
        }
    };
    let (text, buttons) = render_plan(on_date, slot, &plan);
    let buttons_opt = if buttons.is_empty() {
        None
    } else {
        Some(&buttons)
    };
    if let Err(err) = notifier.edit(message_id, &text, buttons_opt).await {
        tracing::warn!(message_id, error = %err, "could not redraw skincare message");
    }
}

pub async fn sync_sent(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    on_date: Date,
    slot: &str,
) {
    let Some(notifier) = notifier else {
        return;
    };
    let row = conn
        .query_one(
            "SELECT external_id FROM notifications WHERE dedupe_key = ? ORDER BY id DESC LIMIT 1",
            params![dedupe_key(on_date, slot)],
        )
        .await;
    let message_id = match row {
        Ok(Some(row)) => row.opt_str("external_id"),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(error = %err, "could not read skincare notification");
            None
        }
    };
    if let Some(message_id) = message_id.filter(|m| !m.is_empty()) {
        redraw(conn, notifier, &message_id, on_date, slot).await;
    }
}

// ── The jobs ─────────────────────────────────────────────────────────────────

async fn run_slot(db: &Db, _redis: Option<&RedisHandle>, slot: &str) -> CoreResult<()> {
    let cfg = load_config();
    let Some(notifier) = build_notifier(Some(&cfg)) else {
        return Ok(());
    };
    let mut conn = db.acquire().await?;
    send_slot(&mut conn, Some(notifier.as_ref()), slot, None).await?;
    conn.commit().await
}

pub async fn morning_job(db: &Db, redis: Option<&RedisHandle>) -> CoreResult<()> {
    run_slot(db, redis, skincare_service::SLOT_MORNING).await
}

pub async fn evening_job(db: &Db, redis: Option<&RedisHandle>) -> CoreResult<()> {
    run_slot(db, redis, skincare_service::SLOT_EVENING).await
}
