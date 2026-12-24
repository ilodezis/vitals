//! The morning brief: deterministic header + one model paragraph + silence on
//! an empty day.
//!
//! Ported from `vitals/services/proactive/brief.py`.

use std::collections::BTreeMap;
use std::sync::Arc;

use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Map, Value};

use vitals_core::alerts_service;
use vitals_core::db::{Conn, Db};
use vitals_core::enums::{Domain, Severity, Source};
use vitals_core::errors::CoreResult;
use vitals_core::i18n;
use vitals_core::params;
use vitals_core::timeutils::{now_local, today_local};
use vitals_environment::environment_context;
use vitals_fitness::nutrition_service;
use vitals_garmin::garmin_service;
use vitals_garmin::models::GarminDaily;
use vitals_integrations::garmin::GarminClient;
use vitals_integrations::llm::CompleteOptions;
use vitals_notify::channels::{build_notifier, Notifier};
use vitals_notify::compose::{self, Block};
use vitals_notify::delivery::{self, SendRequest, CATEGORY_BRIEF};
use vitals_notify::narrative_guard;
use vitals_runtime::RedisHandle;
use vitals_settings::modules_service;
use vitals_settings::prefs;
use vitals_signals::signals_service;

use crate::day_plan;
use crate::digest_service::{self, WeeklyDigest, REPORT_MODE_BRIEF};
use crate::inbound;
use crate::llm::{load_config, Llm};
use crate::util::truthy;

pub const EMPTY_DAY_ALERT_KEY: &str = "brief_empty_day";
pub const _BRIEF_MAX_TOKENS: u32 = 2000;
pub const _BASELINE_DAYS: i64 = 14;
pub const _BASELINE_MIN_DAYS: usize = 4;
pub const BRIEF_WAIT_HOURS: u32 = 5;

pub const BRIEF_SYSTEM: &str = include_str!("prompts/brief_system.txt");

const PROMPT_KEYS: &[&str] = &[
    "date",
    "user_profile",
    "day",
    "day_context",
    "garmin",
    "yesterday",
    "environment",
    "weight",
    "hevy",
    "training",
    "signals",
    "nutrition",
    "alerts",
];

const NUTRITION_TOTAL_FIELDS: &[&str] = &["calories", "protein_g", "fat_g", "carbs_g"];

// ── Assembly ─────────────────────────────────────────────────────────────────

pub async fn headline_context(
    conn: &mut Conn,
    on_date: Option<Date>,
    garmin_daily: Option<&[GarminDaily]>,
) -> CoreResult<Value> {
    let ctx = digest_service::assemble_context(
        conn,
        on_date,
        1,
        REPORT_MODE_BRIEF,
        None,
        digest_service::MAX_PERIOD_DAYS,
    )
    .await?;
    let mut ctx = compose::strip_protocol(&ctx);
    let garmin_present = ctx
        .get("garmin")
        .map(|v| truthy(v) && v.is_object())
        .unwrap_or(false);
    if garmin_present {
        let today = on_date.unwrap_or_else(today_local);
        let owned;
        let rows: &[GarminDaily] = match garmin_daily {
            Some(rows) => rows,
            None => {
                owned = garmin_service::list_daily(conn, _BASELINE_DAYS + 1).await?;
                &owned
            }
        };
        let baseline = baseline_from_rows(rows, today).unwrap_or(Value::Null);
        let baseline_sd = baseline_sd_from_rows(rows, today).unwrap_or(Value::Null);
        if let Some(obj) = ctx.as_object_mut() {
            if let Some(Value::Object(garmin)) = obj.get_mut("garmin") {
                garmin.insert("baseline".into(), baseline);
                garmin.insert("baseline_sd".into(), baseline_sd);
            }
        }
    }
    Ok(ctx)
}

pub async fn build_context(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<Value> {
    let mut ctx = headline_context(conn, on_date, None).await?;
    let today = on_date.unwrap_or_else(today_local);

    let signals = signals_since_yesterday(conn, today).await?;
    let nutrition = if module_enabled(&ctx, "nutrition") {
        yesterday_nutrition(conn, today).await?
    } else {
        Value::Null
    };
    let environment = if module_enabled(&ctx, "environment") {
        last_night_air(conn, today).await
    } else {
        None
    };
    let yesterday = if module_enabled(&ctx, "garmin") {
        yesterday_activity(conn, today).await?
    } else {
        None
    };

    let (answers, answered) = day_plan::resolve(conn, today).await?;
    let (yesterday_answers, yesterday_answered) = day_plan::resolve(conn, today - 1.day()).await?;

    let mut yesterday_obj = Map::new();
    if let Some(answers_map) = yesterday_answers.as_object() {
        for key in &yesterday_answered {
            yesterday_obj.insert(
                key.clone(),
                answers_map.get(key).cloned().unwrap_or(Value::Null),
            );
        }
    }

    let day_value = json!({
        "answers": answers,
        "answered": answered.iter().cloned().collect::<Vec<_>>(),
        "source": if answered.is_empty() { Source::Template.as_str() } else { Source::Manual.as_str() },
        "yesterday": if yesterday_obj.is_empty() { Value::Null } else { Value::Object(yesterday_obj) },
    });

    if let Some(obj) = ctx.as_object_mut() {
        obj.insert(
            "signals".into(),
            match signals {
                Some(list) if !list.is_empty() => Value::Array(list),
                _ => Value::Null,
            },
        );
        obj.insert("nutrition".into(), nutrition);
        obj.insert("environment".into(), environment.unwrap_or(Value::Null));
        obj.insert("yesterday".into(), yesterday.unwrap_or(Value::Null));
        obj.insert("day".into(), day_value);
    }
    Ok(ctx)
}

fn baseline_metric(row: &GarminDaily, key: &str) -> Option<f64> {
    match key {
        "sleep_score" => row.sleep_score.map(|v| v as f64),
        "hrv_avg" => row.hrv_avg,
        "resting_hr" => row.resting_hr.map(|v| v as f64),
        "body_battery_high" => row.body_battery_high.map(|v| v as f64),
        "spo2_lowest" => row.spo2_lowest.map(|v| v as f64),
        _ => None,
    }
}

fn baseline_values(daily: &[GarminDaily], on_date: Date) -> BTreeMap<&'static str, Vec<f64>> {
    let rows: Vec<&GarminDaily> = daily
        .iter()
        .filter(|row| {
            let days = i64::from((on_date - row.date).get_days());
            days > 0 && days <= _BASELINE_DAYS
        })
        .collect();
    let mut out: BTreeMap<&'static str, Vec<f64>> = BTreeMap::new();
    for key in compose::BASELINE_KEYS {
        let values: Vec<f64> = rows
            .iter()
            .filter_map(|row| baseline_metric(row, key))
            .collect();
        if values.len() >= _BASELINE_MIN_DAYS {
            out.insert(*key, values);
        }
    }
    out
}

pub fn baseline_from_rows(daily: &[GarminDaily], on_date: Date) -> Option<Value> {
    let values = baseline_values(daily, on_date);
    if values.is_empty() {
        return None;
    }
    let mut out = Map::new();
    for (key, values) in values {
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        out.insert(key.to_string(), json!(crate::util::round1(mean)));
    }
    Some(Value::Object(out))
}

pub fn baseline_sd_from_rows(daily: &[GarminDaily], on_date: Date) -> Option<Value> {
    let values = baseline_values(daily, on_date);
    if values.is_empty() {
        return None;
    }
    let mut out = Map::new();
    for (key, values) in values {
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let variance = values
            .iter()
            .map(|v| {
                let d = *v - mean;
                d * d
            })
            .sum::<f64>()
            / values.len() as f64;
        let sd = crate::util::round2(variance.sqrt());
        if sd > 0.0 {
            out.insert(key.to_string(), json!(sd));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

async fn signals_since_yesterday(conn: &mut Conn, on_date: Date) -> CoreResult<Option<Vec<Value>>> {
    let rows = signals_service::list_signals(
        conn,
        None,
        None,
        Some(on_date - 1.day()),
        Some(on_date),
        false,
        200,
    )
    .await?;
    let out: Vec<Value> = rows.iter().rev().map(digest_service::signal_row).collect();
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

fn module_enabled(ctx: &Value, key: &str) -> bool {
    ctx.get("coverage")
        .and_then(|c| c.get(key))
        .and_then(|m| m.get("enabled"))
        .map(truthy)
        .unwrap_or(false)
}

async fn last_night_air(conn: &mut Conn, on_date: Date) -> Option<Value> {
    match environment_context::brief_night(conn, on_date).await {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %err, "brief: last night's air unavailable");
            None
        }
    }
}

async fn yesterday_activity(conn: &mut Conn, on_date: Date) -> CoreResult<Option<Value>> {
    let yesterday = on_date - 1.day();
    let Some(row) = garmin_service::get_daily(conn, yesterday).await? else {
        return Ok(None);
    };
    let intensity =
        row.intensity_minutes_moderate.unwrap_or(0) + row.intensity_minutes_vigorous.unwrap_or(0);
    let intensity_value = if intensity == 0 {
        Value::Null
    } else {
        json!(intensity)
    };
    if row.steps.is_none() && row.active_calories.is_none() && intensity_value.is_null() {
        return Ok(None);
    }
    let mut out = Map::new();
    out.insert(
        "date".into(),
        Value::String(yesterday.strftime("%Y-%m-%d").to_string()),
    );
    out.insert(
        "steps".into(),
        row.steps.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "active_calories".into(),
        row.active_calories.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert("intensity_minutes".into(), intensity_value);
    let recap = delivery::find_by_key(conn, &day_plan::dedupe_key(yesterday)).await?;
    let evening_steps = recap
        .and_then(|r| r.payload)
        .and_then(|p| p.get("meta").cloned())
        .and_then(|m| m.get("steps").cloned())
        .unwrap_or(Value::Null);
    out.insert("evening_steps".into(), evening_steps);
    Ok(Some(Value::Object(out)))
}

async fn meals_logged_today(conn: &mut Conn, on_date: Date) -> CoreResult<bool> {
    Ok(!nutrition_service::list_meals_for_date(conn, on_date)
        .await?
        .is_empty())
}

async fn yesterday_nutrition(conn: &mut Conn, on_date: Date) -> CoreResult<Value> {
    let yesterday = on_date - 1.day();
    let meals = nutrition_service::list_meals_for_date(conn, yesterday).await?;
    if meals.is_empty() {
        return Ok(Value::Null);
    }
    let mut totals = Map::new();
    for field in NUTRITION_TOTAL_FIELDS {
        let values: Vec<f64> = meals
            .iter()
            .filter_map(|meal| match *field {
                "calories" => meal.calories,
                "protein_g" => meal.protein_g,
                "fat_g" => meal.fat_g,
                "carbs_g" => meal.carbs_g,
                _ => None,
            })
            .collect();
        if values.is_empty() {
            totals.insert((*field).to_string(), Value::Null);
        } else {
            totals.insert(
                (*field).to_string(),
                json!(crate::util::round1(values.iter().sum())),
            );
        }
    }
    let cfg = load_config();
    Ok(json!({
        "date": yesterday.strftime("%Y-%m-%d").to_string(),
        "calendar_day_closed": true,
        "entries_logged": meals.len(),
        "totals": Value::Object(totals),
        "goals": nutrition_service::get_goals_json(&cfg),
    }))
}

/// The part of the brief context the model needs for a morning paragraph.
pub fn model_view(ctx: &Value) -> Value {
    let mut out = Map::new();
    if let Some(obj) = ctx.as_object() {
        for key in PROMPT_KEYS {
            if let Some(value) = obj.get(*key) {
                out.insert((*key).to_string(), value.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn build_prompt(ctx: &Value) -> String {
    let date_text = ctx
        .get("date")
        .map(crate::util::scalar_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let json_text =
        serde_json::to_string_pretty(&model_view(ctx)).unwrap_or_else(|_| "{}".to_string());
    format!(
        "Данные для утреннего брифа на {date_text} (JSON; не переноси значения между датами):\n\n{json_text}\n\nНапиши утренний разбор: 2-3 предложения."
    )
}

fn models(llm: &dyn Llm) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = Vec::new();
    for name in [llm.brief_model(), llm.digest_model()] {
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            if !out
                .iter()
                .any(|existing| existing.as_deref() == Some(name.as_str()))
            {
                out.push(Some(name));
            }
        }
    }
    if out.is_empty() {
        out.push(None);
    }
    out
}

/// Ask the brief model, then the digest model as fallback. `("", None)` when
/// neither wrote a truthful paragraph: a provider outage costs the paragraph,
/// not the morning brief, because the header already carries the numbers.
pub async fn narrative(llm: &dyn Llm, ctx: &Value) -> (String, Option<String>) {
    let prompt = build_prompt(ctx);
    let garmin = match ctx.get("garmin") {
        None | Some(Value::Null) => json!({}),
        Some(garmin) => garmin.clone(),
    };
    for model in models(llm) {
        let mut options = CompleteOptions::new()
            .system(BRIEF_SYSTEM)
            .max_tokens(_BRIEF_MAX_TOKENS);
        if let Some(m) = &model {
            options = options.model(m.clone());
        }
        let label = model.as_deref().unwrap_or("default");
        let text = match llm.complete_text(&prompt, options).await {
            Ok(text) if !text.trim().is_empty() => text,
            Ok(_) => {
                tracing::warn!(model = %label, "brief narrative returned empty text");
                continue;
            }
            Err(err) => {
                tracing::warn!(model = %label, error = %err, "brief narrative failed");
                continue;
            }
        };
        let problems = narrative_guard::contradictions(&text, &garmin);
        if !problems.is_empty() {
            tracing::warn!(
                model = %label,
                problems = %problems.join("; "),
                "brief narrative contradicts its numbers, dropped"
            );
            continue;
        }
        return (text, model);
    }
    tracing::warn!("brief narrative unavailable; sending the header alone");
    (String::new(), None)
}

pub async fn generate_brief(
    conn: &mut Conn,
    llm: &dyn Llm,
    on_date: Option<Date>,
    source: &str,
) -> CoreResult<Option<WeeklyDigest>> {
    let on_date = on_date.unwrap_or_else(today_local);
    let mut ctx = build_context(conn, Some(on_date)).await?;
    let logged_today = if module_enabled(&ctx, "nutrition") {
        meals_logged_today(conn, on_date).await?
    } else {
        false
    };
    if compose::is_empty_day(&ctx, on_date, logged_today) {
        tracing::info!("no brief for {on_date}: no sleep and nothing new");
        return Ok(None);
    }
    if compose::night_pending(&ctx, on_date) {
        tracing::info!("brief for {on_date}: last night is not scored, recovery dropped");
        ctx = compose::drop_unscored_night(&ctx);
    }

    let mut blocks = compose::header_blocks(&ctx);
    if let Some(day) = day_plan::day_block(ctx.get("day")) {
        blocks.push(day);
    }
    let (tail, tail_model) = narrative(llm, &ctx).await;
    if !tail.is_empty() {
        if let Some(obj) = ctx.as_object_mut() {
            obj.insert("rendered_narrative".into(), Value::String(tail.clone()));
        }
        blocks.push(Block::new(compose::KIND_NARRATIVE, tail, 90));
    }
    let content = compose::render(&blocks);
    let row = digest_service::insert_weekly_digest(
        conn,
        on_date,
        source,
        "daily_brief",
        &content,
        Some(&ctx),
        tail_model.as_deref(),
    )
    .await?;
    Ok(Some(row))
}

pub async fn stored_brief(conn: &mut Conn, on_date: Date) -> CoreResult<Option<WeeklyDigest>> {
    let row = conn
        .query_one(
            "SELECT * FROM weekly_digests WHERE kind = ? AND date = ? AND source = ? \
             ORDER BY id DESC LIMIT 1",
            params!["daily_brief", on_date, Source::Scheduler.as_str()],
        )
        .await?;
    row.as_ref().map(WeeklyDigest::from_row).transpose()
}

pub fn dedupe_key(on_date: Date) -> String {
    format!("brief:{}", on_date.strftime("%Y-%m-%d"))
}

pub fn last_attempt_hour(brief_hour: u32) -> u32 {
    std::cmp::min(brief_hour + BRIEF_WAIT_HOURS, 23)
}

pub async fn night_scored(conn: &mut Conn, on_date: Date) -> CoreResult<bool> {
    let Some(row) = garmin_service::get_daily(conn, on_date).await? else {
        return Ok(true);
    };
    Ok(row.sleep_score.is_some() || row.sleep_seconds.is_some() || row.sleep_end.is_some())
}

// ── Scheduler job ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BriefSyncMode {
    Real,
    Skip,
    Fail,
}

pub struct BriefJobDeps {
    pub notifier: Option<Arc<dyn Notifier>>,
    pub llm: Arc<dyn Llm>,
    pub today: Date,
    pub now: DateTime,
    pub sync_mode: BriefSyncMode,
}

pub async fn brief_job(db: &Db, redis: Option<&RedisHandle>) -> CoreResult<()> {
    let cfg = load_config();
    let notifier = build_notifier(Some(&cfg));
    let llm: Arc<dyn Llm> = Arc::new(vitals_integrations::llm::LlmClient::from_config(&cfg));
    let deps = BriefJobDeps {
        notifier,
        llm,
        today: today_local(),
        now: now_local(),
        sync_mode: BriefSyncMode::Real,
    };
    brief_job_with(db, redis, deps).await
}

pub async fn brief_job_with(
    db: &Db,
    redis: Option<&RedisHandle>,
    deps: BriefJobDeps,
) -> CoreResult<()> {
    let today = deps.today;
    let brief_hour = {
        let mut conn = db.acquire().await?;
        if delivery::already_sent(&mut conn, &dedupe_key(today)).await? {
            return Ok(());
        }
        let settings = prefs::get_prefs(&mut conn).await?;
        settings
            .get("brief_time")
            .and_then(Value::as_str)
            .and_then(prefs::hhmm)
            .map(|(h, _)| h)
            .unwrap_or(11)
    };
    let out_of_patience = deps.now.hour() as u32 >= last_attempt_hour(brief_hour);

    match deps.sync_mode {
        BriefSyncMode::Real => {
            let cfg = load_config();
            let client = GarminClient::from_config(&cfg, redis.cloned());
            if client.is_configured() {
                if let Err(err) = garmin_service::sync_job(db, redis, &client, 2).await {
                    tracing::warn!(error = %err, "garmin sync before the brief failed; using stored data");
                }
            }
        }
        BriefSyncMode::Fail => {
            tracing::warn!("garmin sync before the brief failed; using stored data");
        }
        BriefSyncMode::Skip => {}
    }

    let mut conn = db.acquire().await?;
    let _ = vitals_settings::language_service::get_language(&mut conn, redis).await;

    if modules_service::is_enabled(&mut conn, "signals", None).await {
        // Keep recovery independent of the brief. A failed write leaves Postgres
        // in an aborted transaction and SQLite may still hold a partial batch.
        let recovery = async {
            let rows = inbound::reparse_pending_with(&mut conn, deps.llm.clone()).await?;
            conn.commit().await?;
            CoreResult::Ok(rows)
        }
        .await;
        match recovery {
            Ok(recovered) => {
                if !recovered.is_empty() {
                    tracing::info!(
                        count = recovered.len(),
                        "re-parsed stored message(s) before the brief"
                    );
                }
            }
            Err(err) => {
                conn.rollback().await?;
                tracing::warn!(error = %err, "re-parse sweep before the brief failed");
            }
        }
    }

    let row = match stored_brief(&mut conn, today).await? {
        Some(row) => {
            tracing::info!(%today, "brief: re-sending the stored copy");
            Some(row)
        }
        None => {
            if !out_of_patience && !night_scored(&mut conn, today).await? {
                tracing::info!(%today, "brief postponed: last night is not scored yet");
                conn.commit().await?;
                return Ok(());
            }
            generate_brief(
                &mut conn,
                deps.llm.as_ref(),
                Some(today),
                Source::Scheduler.as_str(),
            )
            .await?
        }
    };
    let Some(row) = row else {
        let message = i18n::t("alert.brief_empty_day", &[]);
        alerts_service::raise_alert(
            &mut conn,
            Domain::System.as_str(),
            Severity::Info.as_str(),
            &message,
            EMPTY_DAY_ALERT_KEY,
            "",
            false,
        )
        .await?;
        conn.commit().await?;
        return Ok(());
    };

    let buttons = row
        .context_json
        .as_ref()
        .and_then(|ctx| ctx.get("day"))
        .and_then(|day| day_plan::buttons_from_context(Some(day), today));
    let text = if buttons.is_some() {
        format!("{}\n\n{}", row.content, day_plan::HINT_FIX)
    } else {
        row.content.clone()
    };
    let mut request = SendRequest::new(text, CATEGORY_BRIEF)
        .dedupe_key(dedupe_key(today))
        .now(deps.now);
    if let Some(buttons) = buttons {
        request = request.buttons(buttons);
    }
    delivery::send(&mut conn, deps.notifier.as_deref(), request).await?;
    alerts_service::resolve_by_key(&mut conn, EMPTY_DAY_ALERT_KEY, "").await?;
    conn.commit().await?;
    Ok(())
}
