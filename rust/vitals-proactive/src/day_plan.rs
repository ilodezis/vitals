//! What kind of day this is — the week template, the evening block, the answers.
//!
//! Ported from `vitals/services/proactive/day_plan.py`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use jiff::civil::{Date, DateTime};
use jiff::{SignedDuration, ToSpan};
use serde_json::{json, Map, Value};

use vitals_core::db::{upsert_setting, Conn, Db, DbRowHelpers};
use vitals_core::enums::Source;
use vitals_core::errors::CoreResult;
use vitals_core::params;
use vitals_core::timeutils::{now_local, today_local};
use vitals_garmin::garmin_service::{self, GarminApi};
use vitals_garmin::models::GarminDaily;
use vitals_notify::channels::{build_notifier, Notifier};
use vitals_notify::compose::{self, Block};
use vitals_notify::delivery::{self, SendRequest, CATEGORY_EVENING};
use vitals_runtime::RedisHandle;
use vitals_signals::signals_service;

use crate::llm::load_config;
use crate::util::{scalar_str, truthy};

pub const SETTINGS_KEY: &str = "week_template";
pub const WEEKDAYS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
pub const WEEKEND: &[&str] = &["sat", "sun"];

pub const LINE_TOMORROW: &str = "Завтра: ";
pub const LINE_TODAY: &str = "Сегодня: ";
pub const LINE_TODAY_PLANNED: &str = "Сегодня по шаблону: ";
pub const HINT_FIX: &str = "Не так? Поправь кнопками ниже.";
pub const ASK_DAY: &str = "Как день? Напиши пару слов — запишу.";

#[derive(Debug, Clone)]
pub struct Question {
    pub key: &'static str,
    pub default: Value,
    /// Legal values in display order, paired with the Russian label.
    pub labels: Vec<(Value, &'static str)>,
    pub in_template: bool,
    pub retrospective: bool,
}

impl Question {
    pub fn label_for(&self, value: &Value) -> Option<&'static str> {
        self.labels
            .iter()
            .find(|(option, _)| answer_eq(option, value))
            .map(|(_, label)| *label)
    }

    pub fn has_label(&self, value: &Value) -> bool {
        self.label_for(value).is_some()
    }
}

fn answer_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Bool(x), Value::Number(n)) | (Value::Number(n), Value::Bool(x)) => {
            n.as_i64().map(|v| (v != 0) == *x).unwrap_or(false)
        }
        _ => a == b,
    }
}

static QUESTIONS_LIST: LazyLock<Vec<Question>> = LazyLock::new(|| {
    vec![
        Question {
            key: "where",
            default: Value::String("office".to_string()),
            labels: vec![
                (Value::String("office".into()), "в офисе"),
                (Value::String("remote".into()), "удалёнка"),
                (Value::String("off".into()), "выходной"),
            ],
            in_template: true,
            retrospective: false,
        },
        Question {
            key: "gym",
            default: Value::Bool(false),
            labels: vec![(Value::Bool(true), "зал"), (Value::Bool(false), "без зала")],
            in_template: true,
            retrospective: false,
        },
        Question {
            key: "load",
            default: Value::String("normal".to_string()),
            labels: vec![
                (Value::String("light".into()), "лёгкий день"),
                (Value::String("normal".into()), "обычный день"),
                (Value::String("heavy".into()), "тяжёлый день"),
            ],
            in_template: false,
            retrospective: true,
        },
    ]
});

pub fn questions() -> &'static [Question] {
    &QUESTIONS_LIST
}

pub fn question_by_key(key: &str) -> Option<&'static Question> {
    questions().iter().find(|q| q.key == key)
}

pub fn template_questions() -> Vec<&'static Question> {
    questions().iter().filter(|q| q.in_template).collect()
}

pub fn plan_questions() -> Vec<&'static Question> {
    questions().iter().filter(|q| !q.retrospective).collect()
}

pub fn recap_questions() -> Vec<&'static Question> {
    questions().iter().filter(|q| q.retrospective).collect()
}

pub fn questions_for(key: &str) -> Vec<&'static Question> {
    match question_by_key(key) {
        Some(q) if q.retrospective => recap_questions(),
        _ => plan_questions(),
    }
}

static DEFAULT_DAY_VALUE: LazyLock<Value> = LazyLock::new(|| {
    let mut m = Map::new();
    for q in template_questions() {
        m.insert(q.key.to_string(), q.default.clone());
    }
    Value::Object(m)
});

static DEFAULT_TEMPLATE_VALUE: LazyLock<Value> = LazyLock::new(|| {
    let mut out = Map::new();
    for day in WEEKDAYS {
        let mut base = match DEFAULT_DAY_VALUE.as_object() {
            Some(m) => m.clone(),
            None => Map::new(),
        };
        base.insert(
            "where".into(),
            Value::String(
                if WEEKEND.contains(day) {
                    "off"
                } else {
                    "office"
                }
                .to_string(),
            ),
        );
        out.insert((*day).to_string(), Value::Object(base));
    }
    Value::Object(out)
});

pub fn default_day() -> &'static Value {
    &DEFAULT_DAY_VALUE
}

pub fn default_template() -> &'static Value {
    &DEFAULT_TEMPLATE_VALUE
}

fn default_day_map(weekday: &str) -> Map<String, Value> {
    let mut day = DEFAULT_DAY_VALUE.as_object().cloned().unwrap_or_default();
    if WEEKEND.contains(&weekday) {
        day.insert("where".into(), Value::String("off".into()));
    } else {
        day.insert("where".into(), Value::String("office".into()));
    }
    day
}

// ── The template ─────────────────────────────────────────────────────────────

pub fn sanitize_day(raw: &Value, weekday: &str) -> Value {
    let mut day = default_day_map(weekday);
    if let Some(raw_obj) = raw.as_object() {
        for question in template_questions() {
            let Some(value) = raw_obj.get(question.key) else {
                continue;
            };
            if question.default.is_boolean() {
                day.insert(question.key.to_string(), Value::Bool(truthy(value)));
            } else if question.has_label(value) {
                day.insert(question.key.to_string(), value.clone());
            }
        }
    }
    Value::Object(day)
}

pub fn sanitize_template(raw: &Value) -> Value {
    let source = raw.as_object();
    let mut out = Map::new();
    for day in WEEKDAYS {
        let day_value = source
            .and_then(|s| s.get(*day))
            .cloned()
            .unwrap_or(Value::Null);
        out.insert((*day).to_string(), sanitize_day(&day_value, day));
    }
    Value::Object(out)
}

pub async fn get_week_template(conn: &mut Conn) -> CoreResult<Value> {
    let query = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params![SETTINGS_KEY],
        )
        .await;
    match query {
        Ok(row) => {
            let raw = row.and_then(|r| r.opt_json("value")).unwrap_or(Value::Null);
            Ok(sanitize_template(&raw))
        }
        Err(err) => {
            tracing::warn!(error = %err, "week template: DB read failed; using defaults");
            Ok(sanitize_template(&Value::Null))
        }
    }
}

pub async fn set_week_template(conn: &mut Conn, template: &Value) -> CoreResult<Value> {
    let clean = sanitize_template(template);
    upsert_setting(conn, SETTINGS_KEY, &clean).await?;
    Ok(clean)
}

pub fn guess_for(template: &Value, on_date: Date) -> Value {
    let weekday = WEEKDAYS[on_date.weekday().to_monday_zero_offset() as usize];
    template
        .get(weekday)
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| default_day().clone())
}

// ── The day's answers ────────────────────────────────────────────────────────

pub async fn resolve(conn: &mut Conn, on_date: Date) -> CoreResult<(Value, BTreeSet<String>)> {
    let row = signals_service::get_day_context(conn, on_date).await?;
    let guess = match row.as_ref().and_then(|r| r.planned.as_ref()) {
        Some(Value::Object(m)) if !m.is_empty() => Value::Object(m.clone()),
        Some(v) if truthy(v) => v.clone(),
        _ => guess_for(&get_week_template(conn).await?, on_date),
    };
    let answers: Map<String, Value> = match row.as_ref().map(|r| &r.answers) {
        Some(Value::Object(m)) if !m.is_empty() => m.clone(),
        _ => Map::new(),
    };
    let mut resolved = match guess {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for (k, v) in &answers {
        resolved.insert(k.clone(), v.clone());
    }
    let answered: BTreeSet<String> = answers.keys().cloned().collect();
    Ok((Value::Object(resolved), answered))
}

pub async fn record_answer(
    conn: &mut Conn,
    on_date: Date,
    key: &str,
    value: Value,
) -> CoreResult<signals_service::DayContext> {
    let row = signals_service::get_day_context(conn, on_date).await?;
    let mut answers = match row.as_ref().map(|r| &r.answers) {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    answers.insert(key.to_string(), value);
    let planned = match row.as_ref().and_then(|r| r.planned.as_ref()) {
        Some(v) if truthy(v) => None,
        _ => Some(guess_for(&get_week_template(conn).await?, on_date)),
    };
    signals_service::set_day_context(
        conn,
        on_date,
        Value::Object(answers),
        planned,
        Source::Manual.as_str(),
    )
    .await
}

pub async fn record_plan(
    conn: &mut Conn,
    on_date: Date,
    planned: &Value,
) -> CoreResult<signals_service::DayContext> {
    let row = signals_service::get_day_context(conn, on_date).await?;
    let answers = match row.as_ref().map(|r| &r.answers) {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => json!({}),
    };
    let source = row
        .as_ref()
        .map(|r| r.source.clone())
        .unwrap_or_else(|| Source::Template.as_str().to_string());
    signals_service::set_day_context(conn, on_date, answers, Some(planned.clone()), &source).await
}

// ── Rendering ────────────────────────────────────────────────────────────────

pub fn describe(answers: &Value) -> String {
    let Some(obj) = answers.as_object() else {
        return String::new();
    };
    let mut words: Vec<&'static str> = Vec::new();
    for question in questions() {
        let Some(value) = obj.get(question.key) else {
            continue;
        };
        if let Some(word) = question.label_for(value) {
            if !word.is_empty() {
                words.push(word);
            }
        }
    }
    words.join(" · ")
}

pub fn encode(value: &Value) -> String {
    match value {
        Value::Bool(b) => {
            if *b {
                "1".to_string()
            } else {
                "0".to_string()
            }
        }
        other => scalar_str(other),
    }
}

pub fn decode(value: &str) -> Value {
    match value {
        "1" => Value::Bool(true),
        "0" => Value::Bool(false),
        other => Value::String(other.to_string()),
    }
}

pub fn exception_buttons(
    current: &Value,
    on_date: Date,
    answered: &BTreeSet<String>,
    questions: &[&Question],
) -> Vec<(String, String)> {
    let mut buttons: Vec<(String, String)> = Vec::new();
    let current_obj = current.as_object();
    for question in questions {
        if answered.contains(question.key) {
            continue;
        }
        let value = current_obj.and_then(|m| m.get(question.key));
        for (option, label) in &question.labels {
            let matches = value.map(|v| answer_eq(option, v)).unwrap_or(false);
            if !matches {
                buttons.push((
                    (*label).to_string(),
                    format!(
                        "ctx:{}:{}:{}",
                        on_date.strftime("%Y-%m-%d"),
                        question.key,
                        encode(option)
                    ),
                ));
            }
        }
    }
    buttons
}

pub fn day_block(day: Option<&Value>) -> Option<Block> {
    let day = day?;
    if !truthy(day) {
        return None;
    }
    let answers = day.get("answers").cloned().unwrap_or_else(|| json!({}));
    let line = describe(&answers);
    if line.is_empty() {
        return None;
    }
    let prefix = if day.get("source").and_then(Value::as_str) == Some(Source::Manual.as_str()) {
        LINE_TODAY
    } else {
        LINE_TODAY_PLANNED
    };
    Some(Block::new(compose::KIND_DAY, format!("{prefix}{line}"), 30))
}

pub fn buttons_from_context(day: Option<&Value>, on_date: Date) -> Option<Vec<(String, String)>> {
    let day = day?;
    if !truthy(day) {
        return None;
    }
    let answers = day.get("answers").cloned().unwrap_or_else(|| json!({}));
    let answered: BTreeSet<String> = day
        .get("answered")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let qs = plan_questions();
    let buttons = exception_buttons(&answers, on_date, &answered, &qs);
    if buttons.is_empty() {
        None
    } else {
        Some(buttons)
    }
}

pub fn redraw(text: &str, answers: &Value, has_buttons: bool) -> String {
    let prefixes = [
        (LINE_TOMORROW, LINE_TOMORROW),
        (LINE_TODAY, LINE_TODAY),
        (LINE_TODAY_PLANNED, LINE_TODAY),
    ];
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        if let Some((_, mapped)) = prefixes.iter().find(|(prefix, _)| line.starts_with(prefix)) {
            lines.push(format!("{mapped}{}", describe(answers)));
        } else if line == HINT_FIX && !has_buttons {
            continue;
        } else {
            lines.push(line.to_string());
        }
    }
    lines.join("\n")
}

pub fn summary_line(
    garmin: Option<&GarminDaily>,
    synced_at: Option<DateTime>,
    now: Option<DateTime>,
) -> String {
    let Some(garmin) = garmin else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(steps) = garmin.steps {
        parts.push(format!("{steps} шагов"));
    }
    if let Some(active) = garmin.active_calories {
        parts.push(format!("{active} ккал актив"));
    }
    let intensity = garmin.intensity_minutes_moderate.unwrap_or(0)
        + garmin.intensity_minutes_vigorous.unwrap_or(0);
    if intensity != 0 {
        parts.push(format!("{intensity} мин интенсивности"));
    }
    if parts.is_empty() {
        return String::new();
    }
    let mut line = format!("Итог дня: {}", parts.join(" · "));
    if let (Some(synced_at), Some(now)) = (synced_at, now) {
        if now.duration_since(synced_at) >= SignedDuration::from_hours(1) {
            let mut when = synced_at.strftime("%H:%M").to_string();
            if synced_at.date() != now.date() {
                when = format!("{} {}", synced_at.strftime("%d.%m"), when);
            }
            line.push_str(&format!(
                "\n⚠️ часы синкались в {when} — итог неполный, открой Garmin Connect"
            ));
        }
    }
    line
}

pub fn dedupe_key(on_date: Date) -> String {
    format!("evening:{}", on_date.strftime("%Y-%m-%d"))
}

pub fn plan_dedupe_key(on_date: Date) -> String {
    format!("evening-plan:{}", on_date.strftime("%Y-%m-%d"))
}

// ── The 23:45 job ────────────────────────────────────────────────────────────

pub struct EveningDeps<'a> {
    pub notifier: Option<Arc<dyn Notifier>>,
    pub now: DateTime,
    pub today: Date,
    pub pulse: Option<&'a dyn GarminApi>,
}

pub async fn evening_job(db: &Db, redis: Option<&RedisHandle>) -> CoreResult<()> {
    evening_job_on(db, redis, None).await
}

/// Evening block for the logical calendar date the tick was scheduled for. A
/// misfire that runs after midnight still closes the day that just ended and
/// plans the new day (scheduled_date + 1), not the day after.
pub async fn evening_job_on(
    db: &Db,
    redis: Option<&RedisHandle>,
    scheduled_date: Option<Date>,
) -> CoreResult<()> {
    let cfg = load_config();
    let notifier = build_notifier(Some(&cfg));
    let client = vitals_integrations::garmin::GarminClient::from_config(&cfg, redis.cloned());
    let deps = EveningDeps {
        notifier,
        now: now_local(),
        today: scheduled_date.unwrap_or_else(today_local),
        pulse: Some(&client),
    };
    evening_job_with(db, redis, deps).await
}

pub async fn evening_job_with(
    db: &Db,
    redis: Option<&RedisHandle>,
    deps: EveningDeps<'_>,
) -> CoreResult<()> {
    let today = deps.today;
    let tomorrow = today + 1.day();
    let mut conn = db.acquire().await?;

    let recap_sent = delivery::already_sent(&mut conn, &dedupe_key(today)).await?;
    if !recap_sent {
        if let Some(client) = deps.pulse {
            if client.is_configured() {
                if let Err(err) = garmin_service::pulse(&mut conn, client, Some(today)).await {
                    tracing::warn!(error = %err, "garmin pulse before the evening block failed; using stored data");
                }
            }
        }
    }
    let _ = redis;

    // ── Today, in hindsight ─────────────────────────────────────────────────
    let (recap_answers, recap_answered) = resolve(&mut conn, today).await?;
    let garmin = garmin_service::get_daily(&mut conn, today).await?;
    let synced_at = garmin_service::last_watch_sync(&mut conn, garmin.as_ref()).await?;
    let summary = summary_line(garmin.as_ref(), synced_at, Some(deps.now));
    let recap_blocks = vec![
        Block::new(compose::KIND_DAY, summary, 10),
        Block::new(compose::KIND_ASK, ASK_DAY, 20),
    ];
    let recap_qs = recap_questions();
    let recap_buttons = exception_buttons(&recap_answers, today, &recap_answered, &recap_qs);
    let mut recap_req = SendRequest::new(compose::render(&recap_blocks), CATEGORY_EVENING)
        .dedupe_key(dedupe_key(today))
        .buttons(recap_buttons)
        .now(deps.now);
    if let Some(steps) = garmin.as_ref().and_then(|g| g.steps) {
        recap_req = recap_req.meta(json!({"steps": steps}));
    }
    delivery::send(&mut conn, deps.notifier.as_deref(), recap_req).await?;

    // ── Tomorrow, as planned ────────────────────────────────────────────────
    let template = get_week_template(&mut conn).await?;
    let planned = guess_for(&template, tomorrow);
    record_plan(&mut conn, tomorrow, &planned).await?;

    let (answers, answered) = resolve(&mut conn, tomorrow).await?;
    let plan_qs = plan_questions();
    let buttons = exception_buttons(&answers, tomorrow, &answered, &plan_qs);
    let mut tomorrow_line = format!("{LINE_TOMORROW}{}", describe(&answers));
    if !buttons.is_empty() {
        tomorrow_line.push_str(&format!("\n{HINT_FIX}"));
    }
    let plan_req = SendRequest::new(tomorrow_line, CATEGORY_EVENING)
        .dedupe_key(plan_dedupe_key(today))
        .buttons(buttons)
        .now(deps.now);
    delivery::send(&mut conn, deps.notifier.as_deref(), plan_req).await?;
    conn.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::{date, datetime};

    #[test]
    fn summary_line_staleness_boundary_and_midnight_date_prefix() {
        let mut g = GarminDaily::new(date(2026, 7, 26));
        g.steps = Some(4200);
        let now = datetime(2026, 7, 26, 23, 45, 0, 0);

        // 59m59s old: fresh, no warning.
        let fresh = datetime(2026, 7, 26, 22, 45, 1, 0);
        assert!(!summary_line(Some(&g), Some(fresh), Some(now)).contains("часы синкались"));

        // Exactly 1h old on same day: warns with HH:MM only.
        let stale_same = datetime(2026, 7, 26, 22, 45, 0, 0);
        let line = summary_line(Some(&g), Some(stale_same), Some(now));
        assert!(line.contains("в 22:45 —"), "{line}");

        // Prior calendar day: warns with DD.MM HH:MM.
        let stale_prev = datetime(2026, 7, 25, 22, 10, 0, 0);
        let line_prev = summary_line(Some(&g), Some(stale_prev), Some(now));
        assert!(line_prev.contains("в 25.07 22:10 —"), "{line_prev}");
    }

    #[test]
    fn guess_for_maps_monday_through_sunday() {
        let tpl = default_template();
        // 2026-07-20 is Monday, 2026-07-25 is Saturday, 2026-07-26 is Sunday.
        assert_eq!(guess_for(tpl, date(2026, 7, 20))["where"], "office");
        assert_eq!(guess_for(tpl, date(2026, 7, 24))["where"], "office");
        assert_eq!(guess_for(tpl, date(2026, 7, 25))["where"], "off");
        assert_eq!(guess_for(tpl, date(2026, 7, 26))["where"], "off");
    }
}
