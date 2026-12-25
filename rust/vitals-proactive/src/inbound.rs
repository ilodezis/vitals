//! What comes back from the channel: button taps, replies, and free text.
//!
//! Ported from `vitals/services/proactive/inbound.py`.

use std::sync::Arc;

use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::Value;

use vitals_core::db::Conn;
use vitals_core::errors::CoreResult;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{now_local, parse_date};
use vitals_integrations::llm::{CompleteOptions, ExtractOptions};
use vitals_notify::channels::Notifier;
use vitals_notify::delivery::{
    self, Notification, SendRequest, CATEGORY_ECHO, CATEGORY_EVENING, CATEGORY_REPLY,
};
use vitals_settings::modules_service;
use vitals_settings::prefs;
use vitals_signals::signals_service::{self, ParseFuture, Parser, Signal};

use crate::day_plan;
use crate::digest_service;
use crate::llm::{llm_client, Llm};
use crate::util::{id_string, py_g, scalar_str, truthy};
use crate::{plan_steps, skincare};

pub const DOMAIN: &str = "signals";
pub const SOURCE: &str = "telegram";

pub const CB_MISPARSE: &str = "mis:";
pub const CB_CONTEXT: &str = "ctx:";
pub const CB_SKINCARE: &str = skincare::CB_PREFIX;
pub const CB_STEP: &str = plan_steps::CB_PREFIX;

pub const COMMAND_REPLY: &str = "Утром приношу разбор, вечером — итог дня.\n\nПиши обычным текстом, как есть: «голова раскалывается», «кофе в 22», «сил совсем нет» — запишу и учту в разборах.\n\nВес, уколы и еду вноси в приложении — здесь их нет.";

const KNOWN_KEYS_LIMIT: usize = 40;
const PARSER_SYSTEM: &str = include_str!("prompts/parser_system.txt");
const REPLY_SYSTEM: &str = include_str!("prompts/reply_system.txt");
const REPLY_MAX_TOKENS: u32 = 800;
const CONTEXT_MESSAGES: i64 = 3;
const REPARSE_PENDING_LIMIT: i64 = 20;
pub const NO_LLM_REPLY: &str = "Сейчас не отвечу — модель недоступна. Загляни в приложение.";
const DAY_FACTS_LIMIT: usize = 4000;
const QUESTION_WORDS: &[&str] = &["почему", "что", "чем", "как", "сколько", "когда", "зачем"];
const DAY_ROLLS_OVER_AT: i8 = 4;

pub fn looks_like_question(text: &str) -> bool {
    let stripped = text.trim();
    if stripped.ends_with('?') {
        return true;
    }
    let lowered = stripped.to_lowercase().replace(',', " ");
    let words: Vec<&str> = lowered.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }
    QUESTION_WORDS.contains(&words[0])
        || (words.len() >= 2 && words[0] == "стоит" && words[1] == "ли")
}

pub fn conversation_day(now: Option<DateTime>) -> Date {
    let moment = now.unwrap_or_else(now_local);
    if moment.hour() < DAY_ROLLS_OVER_AT {
        moment.date() - 1.day()
    } else {
        moment.date()
    }
}

/// The chat an update came from, whichever shape it arrived in.
pub fn chat_id_of(update: &Value) -> Option<String> {
    vitals_integrations::telegram::chat_id_of(update)
}

async fn already_handled(conn: &mut Conn, external_id: &str) -> CoreResult<bool> {
    Ok(
        raw_payload_service::find_raw_payload(conn, DOMAIN, SOURCE, external_id)
            .await?
            .is_some(),
    )
}

pub async fn handle_update(
    conn: &mut Conn,
    update: &Value,
    notifier: Option<&dyn Notifier>,
    parse: Option<&dyn Parser>,
) -> CoreResult<()> {
    let client = llm_client();
    handle_update_with(conn, update, notifier, parse, &client).await
}

pub async fn handle_update_with(
    conn: &mut Conn,
    update: &Value,
    notifier: Option<&dyn Notifier>,
    parse: Option<&dyn Parser>,
    llm: &dyn Llm,
) -> CoreResult<()> {
    let update_id = update.get("update_id").filter(|v| !v.is_null());
    let external_id = update_id.map(|v| format!("tg:{}", scalar_str(v)));
    if let Some(ext) = external_id.as_deref() {
        if already_handled(conn, ext).await? {
            tracing::info!(external_id = ext, "ignoring repeated update");
            return Ok(());
        }
    }
    let enabled = prefs::bot_enabled(conn).await?;

    if let Some(callback) = update.get("callback_query").filter(|v| truthy(v)) {
        let data = callback
            .get("data")
            .filter(|v| truthy(v))
            .map(scalar_str)
            .unwrap_or_default();
        if !enabled && !data.starts_with(CB_SKINCARE) && !data.starts_with(CB_STEP) {
            ack_callback(callback, notifier, "Бот выключен").await;
            tracing::info!("ignoring tap: bot is switched off");
            return Ok(());
        }
        return handle_callback(conn, callback, notifier, external_id.as_deref()).await;
    }

    let message = update
        .get("message")
        .filter(|v| truthy(v))
        .or_else(|| update.get("edited_message").filter(|v| truthy(v)));
    let text = message
        .and_then(|m| m.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Ok(());
    }

    if !enabled {
        signals_service::store_raw_text(
            conn,
            &text,
            external_id.as_deref(),
            SOURCE,
            text.starts_with('/'),
        )
        .await?;
        tracing::info!("stored inbound text unparsed: the signals module is switched off");
        return Ok(());
    }

    let message_obj = message.and_then(Value::as_object);
    let message_id = message_obj.and_then(|m| id_string(m.get("message_id")));
    let reply_to = message_obj
        .and_then(|m| m.get("reply_to_message"))
        .and_then(Value::as_object)
        .and_then(|m| id_string(m.get("message_id")));

    handle_text_with(
        conn,
        &text,
        notifier,
        external_id.as_deref(),
        message_id.as_deref(),
        reply_to.as_deref(),
        parse,
        None,
        llm,
    )
    .await
}

// ── Taps ─────────────────────────────────────────────────────────────────────

async fn ack_callback(callback: &Value, notifier: Option<&dyn Notifier>, toast: &str) {
    let Some(notifier) = notifier else {
        return;
    };
    let callback_id = callback
        .get("id")
        .filter(|v| truthy(v))
        .map(scalar_str)
        .unwrap_or_default();
    if callback_id.is_empty() {
        return;
    }
    if let Err(err) = notifier.answer_callback(&callback_id, toast).await {
        tracing::warn!(callback_id, error = %err, "could not acknowledge tap");
    }
}

async fn handle_callback(
    conn: &mut Conn,
    callback: &Value,
    notifier: Option<&dyn Notifier>,
    external_id: Option<&str>,
) -> CoreResult<()> {
    let data_value = callback.get("data").filter(|v| truthy(v));
    let data = data_value.map(scalar_str).unwrap_or_default();

    if (data.starts_with(CB_MISPARSE) || data.starts_with(CB_CONTEXT))
        && !modules_service::is_enabled(conn, "signals", None).await
    {
        ack_callback(callback, notifier, "Модуль выключен").await;
        tracing::info!("ignoring tap: signals module is switched off");
        return Ok(());
    }

    if data.starts_with(CB_SKINCARE) && !modules_service::is_enabled(conn, "skincare", None).await {
        ack_callback(callback, notifier, "Модуль выключен").await;
        tracing::info!("ignoring tap: skincare module is switched off");
        return Ok(());
    }

    if let Some(ext) = external_id {
        raw_payload_service::upsert_raw_payload(conn, DOMAIN, SOURCE, ext, callback.clone())
            .await?;
    }

    let mut toast = String::new();
    let mut answered: Option<(Date, String)> = None;
    let mut ticked: Option<(Date, String)> = None;
    let mut step_text: Option<String> = None;
    if let Some(batch_id) = data.strip_prefix(CB_MISPARSE) {
        let changed = signals_service::mark_misparse(conn, batch_id).await?;
        toast = if changed > 0 {
            "Убрал из графиков".to_string()
        } else {
            "Уже убрано".to_string()
        };
    } else if data.starts_with(CB_CONTEXT) {
        answered = apply_context(conn, &data).await?;
        if answered.is_some() {
            toast = "Записал".to_string();
        }
    } else if data.starts_with(CB_SKINCARE) {
        if let Some((on_date, slot, applied_toast)) = skincare::apply_tap(conn, &data).await? {
            ticked = Some((on_date, slot));
            toast = applied_toast;
        }
    } else if data.starts_with(CB_STEP) {
        if let Some((applied_toast, text)) =
            plan_steps::apply_tap(conn, &data, now_local().date()).await?
        {
            toast = applied_toast;
            step_text = Some(text);
        }
    }

    ack_callback(callback, notifier, &toast).await;

    if let Some(notifier) = notifier {
        if let Some((on_date, key)) = answered {
            redraw_day_message(conn, callback, on_date, &key, notifier).await;
        }
    }
    let message_id = callback
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| id_string(m.get("message_id")));
    if let (Some(notifier), Some(text), Some(message_id)) =
        (notifier, step_text, message_id.as_deref())
    {
        if let Err(err) = notifier.edit(message_id, &text, None).await {
            tracing::warn!(message_id, error = %err, "could not redraw plan step message");
        }
    }
    if let (Some(notifier), Some((on_date, slot)), Some(message_id)) =
        (notifier, ticked, message_id)
    {
        if !message_id.is_empty() {
            skincare::redraw(conn, notifier, &message_id, on_date, &slot).await;
        }
    }
    Ok(())
}

async fn redraw_day_message(
    conn: &mut Conn,
    callback: &Value,
    on_date: Date,
    key: &str,
    notifier: &dyn Notifier,
) {
    let Some(message) = callback.get("message").and_then(Value::as_object) else {
        return;
    };
    let message_id = id_string(message.get("message_id")).filter(|m| !m.is_empty());
    let text = message
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (Some(message_id), false) = (message_id, text.is_empty()) else {
        return;
    };
    let (answers, answered) = match day_plan::resolve(conn, on_date).await {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(error = %err, "could not resolve day context for redraw");
            return;
        }
    };
    let questions = day_plan::questions_for(key);
    let buttons = day_plan::exception_buttons(&answers, on_date, &answered, &questions);
    let has_buttons = !buttons.is_empty();
    let new_text = day_plan::redraw(&text, &answers, has_buttons);
    let buttons_opt = if has_buttons { Some(&buttons) } else { None };
    if let Err(err) = notifier.edit(&message_id, &new_text, buttons_opt).await {
        tracing::warn!(message_id, error = %err, "could not redraw message");
    }
}

async fn apply_context(conn: &mut Conn, data: &str) -> CoreResult<Option<(Date, String)>> {
    let parts: Vec<&str> = data.splitn(4, ':').collect();
    if parts.len() != 4 {
        tracing::warn!(%data, "unparseable context payload");
        return Ok(None);
    }
    let Some(on_date) = parse_date(parts[1]) else {
        tracing::warn!(%data, "unparseable context payload");
        return Ok(None);
    };
    let key = parts[2];
    let value = parts[3];
    let Some(question) = day_plan::question_by_key(key) else {
        tracing::warn!(%data, "context payload outside the question registry");
        return Ok(None);
    };
    let answer = day_plan::decode(value);
    if !question.has_label(&answer) {
        tracing::warn!(%data, "context payload outside the question registry");
        return Ok(None);
    }
    day_plan::record_answer(conn, on_date, key, answer).await?;
    Ok(Some((on_date, key.to_string())))
}

// ── Text ─────────────────────────────────────────────────────────────────────

fn reply_target(message_id: Option<&str>) -> Option<String> {
    message_id.filter(|m| !m.is_empty()).map(str::to_string)
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_text(
    conn: &mut Conn,
    text: &str,
    notifier: Option<&dyn Notifier>,
    external_id: Option<&str>,
    message_id: Option<&str>,
    reply_to_message_id: Option<&str>,
    parse: Option<&dyn Parser>,
    on_date: Option<Date>,
) -> CoreResult<()> {
    let client = llm_client();
    handle_text_with(
        conn,
        text,
        notifier,
        external_id,
        message_id,
        reply_to_message_id,
        parse,
        on_date,
        &client,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_text_with(
    conn: &mut Conn,
    text: &str,
    notifier: Option<&dyn Notifier>,
    external_id: Option<&str>,
    message_id: Option<&str>,
    reply_to_message_id: Option<&str>,
    parse: Option<&dyn Parser>,
    on_date: Option<Date>,
    llm: &dyn Llm,
) -> CoreResult<()> {
    if text.starts_with('/') {
        signals_service::store_raw_text(conn, text, external_id, SOURCE, true).await?;
        let mut req = SendRequest::new(COMMAND_REPLY, CATEGORY_REPLY);
        if let Some(reply) = reply_target(message_id) {
            req = req.reply_to(reply);
        }
        delivery::send(conn, notifier, req).await?;
        return Ok(());
    }

    let answered = match reply_to_message_id {
        Some(reply_id) => delivery::find_sent(conn, reply_id).await?,
        None => None,
    };
    let to_evening = answered
        .as_ref()
        .is_some_and(|a| a.category == CATEGORY_EVENING);
    if !to_evening && (answered.is_some() || looks_like_question(text)) {
        signals_service::store_raw_text(conn, text, external_id, SOURCE, true).await?;
        answer_to_reply(conn, text, answered.as_ref(), notifier, message_id, llm).await?;
        return Ok(());
    }

    if !modules_service::is_enabled(conn, "signals", None).await {
        signals_service::store_raw_text(conn, text, external_id, SOURCE, false).await?;
        return Ok(());
    }

    let target_date = on_date.unwrap_or_else(|| conversation_day(None));
    let rows: Vec<Signal> = if let Some(parse) = parse {
        signals_service::ingest_text(conn, text, parse, external_id, Some(target_date), SOURCE)
            .await?
    } else {
        let known = known_keys(conn).await?;
        let parser = SignalParser::borrowed(llm, &known);
        signals_service::ingest_text(conn, text, &parser, external_id, Some(target_date), SOURCE)
            .await?
    };

    if rows.is_empty() {
        let mut req = SendRequest::new(
            "Записал. Фактов для графиков тут не нашёл — если что-то важное, скажи прямо.",
            CATEGORY_ECHO,
        );
        if let Some(reply) = reply_target(message_id) {
            req = req.reply_to(reply);
        }
        delivery::send(conn, notifier, req).await?;
        return Ok(());
    }

    let mut req = SendRequest::new(render_echo(&rows), CATEGORY_ECHO).buttons(vec![(
        "не то".to_string(),
        format!("{}{}", CB_MISPARSE, rows[0].batch_id),
    )]);
    if let Some(reply) = reply_target(message_id) {
        req = req.reply_to(reply);
    }
    delivery::send(conn, notifier, req).await?;
    Ok(())
}

async fn answer_to_reply(
    conn: &mut Conn,
    question: &str,
    answered: Option<&Notification>,
    notifier: Option<&dyn Notifier>,
    message_id: Option<&str>,
    llm: &dyn Llm,
) -> CoreResult<()> {
    let context = if let Some(answered) = answered {
        answered
            .payload
            .as_ref()
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        delivery::recent_sent(conn, CONTEXT_MESSAGES)
            .await?
            .iter()
            .filter_map(|row| {
                row.payload
                    .as_ref()
                    .and_then(|p| p.get("text"))
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let facts = day_facts(conn).await?;
    let text = match answer_reply_with(llm, question, &context, &facts).await {
        Ok(text) if !text.is_empty() => text,
        Ok(_) => {
            tracing::warn!("reply LLM returned empty text");
            NO_LLM_REPLY.to_string()
        }
        Err(err) => {
            tracing::warn!(error = %err, "could not answer a reply");
            NO_LLM_REPLY.to_string()
        }
    };
    let mut req = SendRequest::new(text, CATEGORY_REPLY);
    if let Some(reply) = reply_target(message_id) {
        req = req.reply_to(reply);
    }
    delivery::send(conn, notifier, req).await?;
    Ok(())
}

fn compact_day_facts(context: &Value, max_chars: usize) -> String {
    let Some(obj) = context.as_object() else {
        return String::new();
    };
    let priority_keys = [
        "date",
        "garmin",
        "weight",
        "day",
        "nutrition",
        "environment",
        "yesterday",
        "signals",
        "alerts",
        "hevy",
        "training",
    ];
    let mut picked = serde_json::Map::new();
    for key in priority_keys {
        if let Some(value) = obj.get(key).filter(|v| !v.is_null()) {
            picked.insert(key.to_string(), value.clone());
        }
    }
    // Preserve extra keys from compact/legacy context snapshots when space allows.
    for (key, value) in obj {
        if !value.is_null() && !picked.contains_key(key) {
            picked.insert(key.clone(), value.clone());
        }
    }
    if picked.is_empty() {
        return String::new();
    }
    if let Ok(text) = serde_json::to_string(&Value::Object(picked.clone())) {
        if text.chars().count() <= max_chars {
            return text;
        }
    }
    // Drop non-priority keys first, then lowest-priority sections so the output stays valid JSON.
    let extra_keys: Vec<String> = picked
        .keys()
        .filter(|k| !priority_keys.contains(&k.as_str()))
        .cloned()
        .collect();
    for key in extra_keys {
        picked.remove(&key);
        if let Ok(text) = serde_json::to_string(&Value::Object(picked.clone())) {
            if text.chars().count() <= max_chars {
                return text;
            }
        }
    }
    for key in priority_keys.iter().rev() {
        if *key == "date" {
            continue;
        }
        picked.remove(*key);
        if let Ok(text) = serde_json::to_string(&Value::Object(picked.clone())) {
            if text.chars().count() <= max_chars {
                return text;
            }
        }
    }
    "{}".to_string()
}

#[doc(hidden)]
pub fn compact_day_facts_for_test(context: &Value, max_chars: usize) -> String {
    compact_day_facts(context, max_chars)
}

async fn day_facts(conn: &mut Conn) -> CoreResult<String> {
    let digest = digest_service::latest_digest(conn, "daily_brief").await?;
    let Some(digest) = digest else {
        return Ok(String::new());
    };
    let Some(context) = digest.context_json.as_ref().filter(|v| truthy(v)) else {
        return Ok(String::new());
    };
    Ok(compact_day_facts(context, DAY_FACTS_LIMIT))
}

fn fmt_num(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        py_g(value)
    }
}

pub fn render_echo(rows: &[Signal]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for row in rows {
        let mut bits: Vec<String> = vec![signals_service::normalize_key(&row.key)];
        if let Some(value_num) = row.value_num {
            let number = fmt_num(value_num);
            if let Some(unit) = row.unit.as_deref().filter(|u| !u.is_empty()) {
                bits.push(format!("{number} {unit}"));
            } else if row.kind == "state" || row.kind == "symptom" {
                bits.push(format!("{number}/5"));
            } else {
                bits.push(number);
            }
        }
        if let Some(at_time) = row.at_time {
            bits.push(format!("в {:02}:{:02}", at_time.hour(), at_time.minute()));
        }
        let parsed = bits.join(" ");
        let note = row.note.as_deref().filter(|n| !n.is_empty());
        match note {
            Some(note) => lines.push(format!("• {note} → {parsed}")),
            None => lines.push(format!("• {parsed}")),
        }
    }
    format!("Записал:\n{}", lines.join("\n"))
}

// ── LLM ──────────────────────────────────────────────────────────────────────

pub async fn known_keys(conn: &mut Conn) -> CoreResult<Vec<String>> {
    let stats = signals_service::key_frequency(conn, None, None, true).await?;
    Ok(stats
        .into_iter()
        .take(KNOWN_KEYS_LIMIT)
        .map(|s| s.key)
        .collect())
}

fn parser_system(known: &[String]) -> String {
    let vocabulary = if known.is_empty() {
        "пока пусто".to_string()
    } else {
        known.join(", ")
    };
    format!(
        "{PARSER_SYSTEM}\n\nУже использованные ключи — переиспользуй подходящий, новый заводи только если ни один не подходит: {vocabulary}"
    )
}

fn parse_signals_payload(result: Value) -> Result<Vec<Value>, String> {
    let Some(map) = result.as_object() else {
        return Err(format!(
            "signal parser returned non-object JSON: {}",
            result
        ));
    };
    if map.contains_key("_unparsed") {
        let raw = map
            .get("_unparsed")
            .map(Value::to_string)
            .unwrap_or_default();
        return Err(format!("signal parser returned unparseable JSON: {raw}"));
    }
    if map.get("_truncated").and_then(Value::as_bool) == Some(true) {
        return Err("signal parser response was truncated by the token limit".to_string());
    }
    match map.get("signals") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(other) => Err(format!(
            "signal parser field 'signals' is not an array: {other}"
        )),
    }
}

enum LlmRef<'a> {
    Owned(Arc<dyn Llm>),
    Borrowed(&'a dyn Llm),
}

impl LlmRef<'_> {
    fn as_llm(&self) -> &dyn Llm {
        match self {
            LlmRef::Owned(arc) => arc.as_ref(),
            LlmRef::Borrowed(r) => *r,
        }
    }
}

pub struct SignalParser<'a> {
    llm: LlmRef<'a>,
    system: String,
}

impl SignalParser<'static> {
    pub fn new(llm: Arc<dyn Llm>, known: &[String]) -> Self {
        Self {
            llm: LlmRef::Owned(llm),
            system: parser_system(known),
        }
    }
}

impl<'a> SignalParser<'a> {
    fn borrowed(llm: &'a dyn Llm, known: &[String]) -> Self {
        Self {
            llm: LlmRef::Borrowed(llm),
            system: parser_system(known),
        }
    }
}

impl Parser for SignalParser<'_> {
    fn parse<'a>(&'a self, text: &'a str) -> ParseFuture<'a> {
        Box::pin(async move {
            let result = self
                .llm
                .as_llm()
                .extract_json(text, ExtractOptions::new().system(self.system.clone()))
                .await
                .map_err(|e| e.to_string())?;
            parse_signals_payload(result)
        })
    }
}

pub fn make_signal_parser(known: &[String]) -> SignalParser<'static> {
    let llm: Arc<dyn Llm> = Arc::new(llm_client());
    SignalParser::new(llm, known)
}

pub async fn reparse_pending(conn: &mut Conn) -> CoreResult<Vec<Signal>> {
    let known = known_keys(conn).await?;
    let parser = make_signal_parser(&known);
    signals_service::reparse_unparsed_limited(
        conn,
        &parser,
        REPARSE_PENDING_LIMIT,
        signals_service::REPARSE_WINDOW_DAYS,
    )
    .await
}

pub async fn reparse_pending_with(conn: &mut Conn, llm: Arc<dyn Llm>) -> CoreResult<Vec<Signal>> {
    let known = known_keys(conn).await?;
    let parser = SignalParser::new(llm, &known);
    signals_service::reparse_unparsed_limited(
        conn,
        &parser,
        REPARSE_PENDING_LIMIT,
        signals_service::REPARSE_WINDOW_DAYS,
    )
    .await
}

pub async fn extract_json(
    llm: &dyn Llm,
    text: &str,
    known: &[String],
) -> Result<Vec<Value>, String> {
    let parser = SignalParser::borrowed(llm, known);
    parser.parse(text).await
}

pub async fn answer_reply_with(
    llm: &dyn Llm,
    question: &str,
    context: &str,
    facts: &str,
) -> Result<String, String> {
    let mut parts: Vec<String> = Vec::new();
    if !context.is_empty() {
        parts.push(format!("Последние сообщения бота:\n{context}"));
    }
    if !facts.is_empty() {
        parts.push(format!("Данные последнего разбора дня (JSON):\n{facts}"));
    }
    parts.push(format!("Вопрос:\n{question}"));
    let prompt = parts.join("\n\n");
    llm.complete_text(
        &prompt,
        CompleteOptions::new()
            .system(REPLY_SYSTEM)
            .max_tokens(REPLY_MAX_TOKENS),
    )
    .await
    .map_err(|e| e.to_string())
}

pub async fn answer_reply(question: &str, context: &str, facts: &str) -> Result<String, String> {
    let client = llm_client();
    answer_reply_with(&client, question, context, facts).await
}
