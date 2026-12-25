//! The gate every outgoing message passes through: may this be sent, and was it.
//!
//! Five rules, in the order they're checked:
//! 1. No channel → nothing happens.
//! 2. Module off (`bot_enabled`, the emergency switch) → nothing happens.
//! 3. Dedupe: a `dedupe_key` already in the journal means this message went out.
//! 4. Quiet hours hold back nudges and environment alerts.
//! 5. The daily budget covers brief, evening and nudge.
//!
//! Ported from `vitals/services/proactive/delivery.py`.

use crate::channels::{Buttons, Notifier};
use crate::format::is_truthy;
use jiff::civil::{Date, DateTime, Time};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tracing::{info, warn};
use vitals_core::alerts_service;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Severity};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::timeutils::{format_iso_dt, now_local};
use vitals_settings::prefs;

// Categories. Only the first three are the bot talking first.
pub const CATEGORY_BRIEF: &str = "brief";
pub const CATEGORY_EVENING: &str = "evening";
pub const CATEGORY_NUDGE: &str = "nudge";
pub const CATEGORY_REPLY: &str = "reply";
pub const CATEGORY_ECHO: &str = "echo";
// A send the owner asked for from the web ("Отправить тестовое"): it exists to
// catch broken formatting, so it must go out even when today's brief already did,
// and it is not the bot talking first — hence off-budget and outside quiet hours.
pub const CATEGORY_TEST: &str = "test";
// The bedroom-air station telling the owner something is wrong with the room.
pub const CATEGORY_ENVIRONMENT: &str = "environment";
// The morning / evening skincare checklist.
pub const CATEGORY_SKINCARE: &str = "skincare";
// A step of the plan whose day has come. The owner set the date himself, so it
// is off-budget and goes out at the time he chose.
pub const CATEGORY_STEP: &str = "step";

pub const INITIATIVE_CATEGORIES: &[&str] = &[CATEGORY_BRIEF, CATEGORY_EVENING, CATEGORY_NUDGE];
// Messages the evening block sends (recap + tomorrow's plan) — what nudges must
// leave room for.
pub const EVENING_BLOCK_MESSAGES: i64 = 2;
// Held back by quiet hours. Wider than the budget set on purpose.
pub const QUIET_HOURS_CATEGORIES: &[&str] = &[CATEGORY_NUDGE, CATEGORY_ENVIRONMENT];

// One alert per channel while its sends fail (entity = the channel name).
pub const DELIVERY_ALERT_KEY: &str = "proactive.delivery_failed";
/// In-flight reservations older than this are treated as abandoned (e.g. crash
/// or deploy between reserve and finalize) so they stop blocking `dedupe_key`.
pub const PENDING_TTL_SECONDS: i64 = 300;

// Fallbacks only — the live values come from `prefs` (the settings card), which
// is why they are read per send rather than captured at import.
pub const DAILY_BUDGET: i64 = prefs::DEFAULT_DAILY_BUDGET;

pub fn default_quiet_start() -> Time {
    prefs::as_time(prefs::DEFAULT_QUIET_START).unwrap_or(Time::MIN)
}

pub fn default_quiet_end() -> Time {
    prefs::as_time(prefs::DEFAULT_QUIET_END).unwrap_or(Time::MIN)
}

/// One journal row: what the app actually sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub id: i64,
    pub sent_at: DateTime,
    pub category: String,
    pub dedupe_key: Option<String>,
    pub channel: String,
    pub external_id: Option<String>,
    pub payload: Option<Value>,
}

impl Notification {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        let id = row
            .int("id")
            .ok_or_else(|| CoreError::Db("notification row missing id".to_string()))?;
        let sent_at = row
            .datetime("sent_at")
            .ok_or_else(|| CoreError::Db("notification row missing sent_at".to_string()))?;
        Ok(Self {
            id,
            sent_at,
            category: row.str("category").unwrap_or_default(),
            dedupe_key: row.opt_str("dedupe_key"),
            channel: row.str("channel").unwrap_or_default(),
            external_id: row.opt_str("external_id"),
            payload: row.opt_json("payload"),
        })
    }

    /// API/MCP serialization (mirrors `serialize_row`: omits unset optional
    /// columns, formats `sent_at` as ISO with local offset).
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".to_string(), json!(self.id));
        map.insert(
            "sent_at".to_string(),
            json!(format_iso_dt(self.sent_at, false, true)),
        );
        map.insert("category".to_string(), json!(self.category));
        if let Some(key) = &self.dedupe_key {
            map.insert("dedupe_key".to_string(), json!(key));
        }
        map.insert("channel".to_string(), json!(self.channel));
        if let Some(external_id) = &self.external_id {
            map.insert("external_id".to_string(), json!(external_id));
        }
        if let Some(payload) = &self.payload {
            map.insert("payload".to_string(), payload.clone());
        }
        Value::Object(map)
    }
}

/// Request for [`send`]. Build with [`SendRequest::new`] and the chained setters.
#[derive(Debug, Clone, Default)]
pub struct SendRequest {
    pub text: String,
    pub category: String,
    pub dedupe_key: Option<String>,
    pub buttons: Option<Buttons>,
    pub reply_to: Option<String>,
    pub now: Option<DateTime>,
    pub meta: Option<Value>,
}

impl SendRequest {
    pub fn new(text: impl Into<String>, category: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            category: category.into(),
            ..Self::default()
        }
    }

    pub fn dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }

    pub fn buttons(mut self, buttons: Buttons) -> Self {
        self.buttons = if buttons.is_empty() {
            None
        } else {
            Some(buttons)
        };
        self
    }

    pub fn reply_to(mut self, reply_to: impl Into<String>) -> Self {
        self.reply_to = Some(reply_to.into());
        self
    }

    pub fn now(mut self, now: DateTime) -> Self {
        self.now = Some(now);
        self
    }

    pub fn meta(mut self, meta: Value) -> Self {
        self.meta = Some(meta);
        self
    }
}

/// Is `at` inside the quiet window? Handles a window that wraps midnight,
/// because the settings card lets the owner set exactly that.
pub fn in_quiet_hours(at: Time, start: Time, end: Time) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        start <= at && at < end
    } else {
        at >= start || at < end
    }
}

fn is_pending_payload(payload: Option<&Value>) -> bool {
    payload
        .and_then(|v| v.get("_delivery_pending"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn is_ambiguous_payload(payload: Option<&Value>) -> bool {
    payload
        .and_then(|v| v.get("_delivery_status"))
        .and_then(Value::as_str)
        == Some("ambiguous")
}

fn is_ambiguous_send_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    [
        "timed out",
        "timeout",
        "error decoding response body",
        "connection reset",
        "broken pipe",
        "eof",
        "unexpected eof",
        "stream closed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// How much of today's budget is spent (self-initiated messages only), or how
/// many of `categories` went out today. Pending in-flight placeholders are
/// excluded so a crashed process never consumes daily budget.
pub async fn sent_today(
    conn: &mut Conn,
    on_date: Option<Date>,
    categories: Option<&[&str]>,
) -> CoreResult<i64> {
    let on_date = on_date.unwrap_or_else(|| now_local().date());
    let categories = categories.unwrap_or(INITIATIVE_CATEGORIES);
    if categories.is_empty() {
        return Ok(0);
    }
    let start = on_date.at(0, 0, 0, 0);
    let end = on_date
        .tomorrow()
        .map_err(|_| CoreError::Validation(format!("invalid date {on_date}")))?
        .at(0, 0, 0, 0);
    let placeholders = std::iter::repeat_n("?", categories.len())
        .collect::<Vec<_>>()
        .join(", ");
    let mut params: Vec<SqlVal> = Vec::with_capacity(categories.len() + 2);
    for category in categories {
        params.push(SqlVal::Text((*category).to_string()));
    }
    params.push(SqlVal::DateTime(start));
    params.push(SqlVal::DateTime(end));
    let sql = format!(
        "SELECT payload FROM notifications WHERE category IN ({placeholders}) \
         AND sent_at >= ? AND sent_at < ?"
    );
    let rows = conn.query_all(&sql, params).await?;
    let count = rows
        .iter()
        .filter(|row| {
            let payload = row.opt_json("payload");
            !is_pending_payload(payload.as_ref())
        })
        .count();
    Ok(count as i64)
}

/// May one more `category` message go out today? See rule 5 above.
pub async fn within_budget(
    conn: &mut Conn,
    category: &str,
    on_date: Date,
    budget: i64,
) -> CoreResult<bool> {
    let evening_sent = sent_today(conn, Some(on_date), Some(&[CATEGORY_EVENING])).await?;
    if category == CATEGORY_EVENING && evening_sent > 0 {
        // The block was admitted with its first message; its second half rides on it.
        return Ok(true);
    }
    let mut spent = sent_today(conn, Some(on_date), None).await?;
    if category == CATEGORY_NUDGE {
        spent += (EVENING_BLOCK_MESSAGES - evening_sent).max(0);
    }
    Ok(spent < budget)
}

/// The journal row for a message id — how an incoming reply finds the context
/// it is replying to.
pub async fn find_sent(conn: &mut Conn, external_id: &str) -> CoreResult<Option<Notification>> {
    let row = conn
        .query_one(
            "SELECT * FROM notifications WHERE external_id = ? ORDER BY id DESC LIMIT 1",
            vitals_core::params![external_id],
        )
        .await?;
    row.as_ref().map(Notification::from_row).transpose()
}

/// The last few messages we sent, oldest first — the context a question typed
/// without Telegram's Reply has to be read against. Excludes pending placeholders.
pub async fn recent_sent(conn: &mut Conn, limit: i64) -> CoreResult<Vec<Notification>> {
    let limit = limit.max(0);
    let fetch_limit = limit.saturating_add(16);
    let rows = conn
        .query_all(
            "SELECT * FROM notifications ORDER BY id DESC LIMIT ?",
            vitals_core::params![fetch_limit],
        )
        .await?;
    let mut out = Vec::with_capacity(limit as usize);
    for row in rows {
        let notif = Notification::from_row(&row)?;
        if is_pending_payload(notif.payload.as_ref()) {
            continue;
        }
        out.push(notif);
        if out.len() as i64 >= limit {
            break;
        }
    }
    out.reverse();
    Ok(out)
}

/// Recent notifications newest-first (the MCP `get_proactive_state` journal).
/// Excludes pending in-flight placeholders.
pub async fn list_recent(conn: &mut Conn, limit: i64) -> CoreResult<Vec<Notification>> {
    let limit = limit.max(0);
    let fetch_limit = limit.saturating_add(16);
    let rows = conn
        .query_all(
            "SELECT * FROM notifications ORDER BY sent_at DESC, id DESC LIMIT ?",
            vitals_core::params![fetch_limit],
        )
        .await?;
    let mut out = Vec::with_capacity(limit as usize);
    for row in rows {
        let notif = Notification::from_row(&row)?;
        if is_pending_payload(notif.payload.as_ref()) {
            continue;
        }
        out.push(notif);
        if out.len() as i64 >= limit {
            break;
        }
    }
    Ok(out)
}

/// The journal row a keyed message left, if it went out.
pub async fn find_by_key(conn: &mut Conn, dedupe_key: &str) -> CoreResult<Option<Notification>> {
    let row = conn
        .query_one(
            "SELECT * FROM notifications WHERE dedupe_key = ? LIMIT 1",
            vitals_core::params![dedupe_key],
        )
        .await?;
    row.as_ref().map(Notification::from_row).transpose()
}

pub async fn already_sent(conn: &mut Conn, dedupe_key: &str) -> CoreResult<bool> {
    already_sent_at(conn, dedupe_key, now_local()).await
}

async fn already_sent_at(conn: &mut Conn, dedupe_key: &str, now: DateTime) -> CoreResult<bool> {
    let row = conn
        .query_one(
            "SELECT sent_at, payload FROM notifications WHERE dedupe_key = ? LIMIT 1",
            vitals_core::params![dedupe_key],
        )
        .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let payload = row.opt_json("payload");
    if is_pending_payload(payload.as_ref()) {
        if let Some(sent_at) = row.opt_datetime("sent_at") {
            let age = now.duration_since(sent_at).as_secs();
            if age > PENDING_TTL_SECONDS {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn pref_time(settings: &Value, key: &str, default: Time) -> Time {
    settings
        .get(key)
        .and_then(Value::as_str)
        .and_then(prefs::as_time)
        .unwrap_or(default)
}

fn pref_budget(settings: &Value) -> i64 {
    settings
        .get("daily_budget")
        .and_then(Value::as_i64)
        .unwrap_or(DAILY_BUDGET)
}

fn build_payload(text: &str, buttons: Option<&Buttons>, meta: Option<&Value>) -> Value {
    let buttons_value = match buttons {
        Some(list) if !list.is_empty() => Value::Array(
            list.iter()
                .map(|(label, data)| json!([label, data]))
                .collect(),
        ),
        _ => Value::Null,
    };
    let mut payload = Map::new();
    payload.insert("text".to_string(), json!(text));
    payload.insert("buttons".to_string(), buttons_value);
    if let Some(meta) = meta {
        if is_truthy(meta) {
            payload.insert("meta".to_string(), meta.clone());
        }
    }
    Value::Object(payload)
}

/// Reserve the journal/dedupe row and commit it before any network I/O.
/// Reclaims an abandoned `_delivery_pending` row older than `PENDING_TTL_SECONDS`.
/// Returns `None` when another worker/reservation already owns the dedupe key.
async fn reserve_notification(
    conn: &mut Conn,
    now: DateTime,
    category: &str,
    dedupe_key: Option<&str>,
    channel: &str,
) -> CoreResult<Option<i64>> {
    if let Some(key) = dedupe_key {
        if let Some(existing) = conn
            .query_one(
                "SELECT id, sent_at, payload FROM notifications WHERE dedupe_key = ? LIMIT 1",
                vitals_core::params![key],
            )
            .await?
        {
            let payload = existing.opt_json("payload");
            if is_ambiguous_payload(payload.as_ref()) {
                return Ok(None);
            }
            if is_pending_payload(payload.as_ref()) {
                let stale = existing
                    .opt_datetime("sent_at")
                    .map(|sent_at| now.duration_since(sent_at).as_secs() > PENDING_TTL_SECONDS)
                    .unwrap_or(false);
                if stale {
                    if let Some(stale_id) = existing.int("id") {
                        conn.execute(
                            "DELETE FROM notifications WHERE id = ?",
                            vitals_core::params![stale_id],
                        )
                        .await?;
                    }
                } else {
                    return Ok(None);
                }
            } else {
                return Ok(None);
            }
        }
    }
    let pending = json!({ "_delivery_pending": true });
    let row = conn
        .query_one(
            "INSERT INTO notifications (sent_at, category, dedupe_key, channel, external_id, payload) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT DO NOTHING RETURNING id",
            vec![
                SqlVal::DateTime(now),
                SqlVal::Text(category.to_string()),
                SqlVal::text_opt(dedupe_key.map(str::to_string)),
                SqlVal::Text(channel.to_string()),
                SqlVal::NullText,
                SqlVal::Json(pending),
            ],
        )
        .await?;
    Ok(row.and_then(|r| r.int("id")))
}

/// Send if allowed, and journal what was sent. `None` = nothing went out.
/// `meta` is journalled beside the text for a later message to read back —
/// numbers, so nobody has to parse them out of the wording.
///
/// Delivery uses an outbox-style reservation: the intent row (including the
/// unique `dedupe_key`) is committed on `conn` before `notifier.send` is
/// called, so a concurrent tick or a caller rollback can never lose the
/// journal or send a duplicate. This function commits its own state changes;
/// callers must not wrap the network send in an outer transaction expecting
/// rollback to undo it.
pub async fn send(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    req: SendRequest,
) -> CoreResult<Option<Notification>> {
    let Some(notifier) = notifier else {
        return Ok(None);
    };
    if req.text.trim().is_empty() {
        return Ok(None);
    }
    let settings = prefs::get_prefs(conn).await?;
    // The emergency switch. Checked here because *every* outgoing message —
    // brief, evening block, nudge, echo, reply, the test send — passes through
    // this one function.
    if !settings
        .get("bot_enabled")
        .map(is_truthy)
        .unwrap_or(prefs::DEFAULT_BOT_ENABLED)
    {
        info!(category = %req.category, "skipping {}: proactive bot is switched off", req.category);
        return Ok(None);
    }

    let now = req.now.unwrap_or_else(now_local);
    let dedupe_key = req.dedupe_key.clone().filter(|key| !key.is_empty());
    if let Some(key) = dedupe_key.as_deref() {
        if already_sent_at(conn, key, now).await? {
            info!(category = %req.category, key = key, "skipping {}: already sent ({})", req.category, key);
            return Ok(None);
        }
    }
    let is_initiative = INITIATIVE_CATEGORIES.contains(&req.category.as_str());
    let is_quiet = QUIET_HOURS_CATEGORIES.contains(&req.category.as_str());
    if is_initiative || is_quiet {
        if is_quiet {
            let start = pref_time(&settings, "quiet_start", default_quiet_start());
            let end = pref_time(&settings, "quiet_end", default_quiet_end());
            if in_quiet_hours(now.time(), start, end) {
                info!(
                    category = %req.category,
                    time = %now.time(),
                    "skipping {}: quiet hours ({})",
                    req.category,
                    now.time()
                );
                return Ok(None);
            }
        }
        let budget = pref_budget(&settings);
        if is_initiative && !within_budget(conn, &req.category, now.date(), budget).await? {
            info!(
                category = %req.category,
                budget,
                "skipping {}: daily budget of {} used",
                req.category,
                budget
            );
            return Ok(None);
        }
    }

    let channel = notifier.channel().to_string();
    // Reserve and commit the journal/dedupe intent BEFORE the network call.
    // A failing INSERT here means we must not send at all.
    let Some(id) =
        reserve_notification(conn, now, &req.category, dedupe_key.as_deref(), &channel).await?
    else {
        info!(
            category = %req.category,
            key = dedupe_key.as_deref().unwrap_or(""),
            "skipping {}: already reserved/sent",
            req.category
        );
        return Ok(None);
    };
    conn.commit().await?;

    let external_id = match notifier
        .send(&req.text, req.buttons.as_ref(), req.reply_to.as_deref())
        .await
    {
        Ok(id) => id,
        Err(err) => {
            if is_ambiguous_send_error(&err) {
                warn!(
                    category = %req.category,
                    error = %err,
                    "delivery outcome ambiguous for {}; keeping reservation to prevent duplicates",
                    req.category
                );
                let ambiguous = json!({
                    "_delivery_status": "ambiguous",
                    "error": err.chars().take(200).collect::<String>(),
                });
                conn.execute(
                    "UPDATE notifications SET payload = ? WHERE id = ?",
                    vec![SqlVal::Json(ambiguous), SqlVal::Int(id)],
                )
                .await?;
            } else {
                warn!(
                    category = %req.category,
                    error = %err,
                    "delivery failed for {}; message dropped and reservation released",
                    req.category
                );
                // Release the reservation so the next tick may retry; never leave
                // a definitively failed send blocked forever by its dedupe key.
                conn.execute(
                    "DELETE FROM notifications WHERE id = ?",
                    vitals_core::params![id],
                )
                .await?;
            }
            let message = i18n::t("alert.delivery_failed", &[("channel", channel.clone())]);
            alerts_service::raise_alert(
                conn,
                Domain::System.as_str(),
                Severity::Warn.as_str(),
                &message,
                DELIVERY_ALERT_KEY,
                &channel,
                false,
            )
            .await?;
            conn.commit().await?;
            return Ok(None);
        }
    };

    let payload = build_payload(&req.text, req.buttons.as_ref(), req.meta.as_ref());
    let external_id = if external_id.is_empty() {
        None
    } else {
        Some(external_id)
    };
    // Message went out: finalize the already-durable row first so a rollback
    // of anything else on this connection cannot erase the success journal.
    conn.execute(
        "UPDATE notifications SET sent_at = ?, external_id = ?, payload = ? WHERE id = ?",
        vec![
            SqlVal::DateTime(now),
            SqlVal::text_opt(external_id.clone()),
            SqlVal::Json(payload.clone()),
            SqlVal::Int(id),
        ],
    )
    .await?;
    conn.commit().await?;
    let _ = alerts_service::resolve_by_key(conn, DELIVERY_ALERT_KEY, &channel).await?;
    conn.commit().await?;
    Ok(Some(Notification {
        id,
        sent_at: now,
        category: req.category,
        dedupe_key,
        channel,
        external_id,
        payload: Some(payload),
    }))
}
