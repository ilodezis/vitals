//! What today looks like — the assembly behind `GET /today` and
//! `GET /api/v1/today`.
//!
//! Ported from `vitals/services/today_service.py`. There is one assembly,
//! [`collect`], and it speaks in values: numbers, dates, kinds and tones.
//! [`build`] phrases it for the server-rendered page; the JSON API hands it to
//! the React screen, which phrases it in the reader's language.

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use vitals_core::analytics::project_from_level;
use vitals_core::config::CoreConfig;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::enums::Severity;
use vitals_core::i18n::{self, decimal};
use vitals_core::timeutils::{now_local, parse_date, parse_datetime, today_local};
use vitals_core::CoreResult;
use vitals_fitness::nutrition_service;
use vitals_garmin::garmin_service;
use vitals_garmin::models::GarminDaily;
use vitals_proactive::{brief, day_plan};
use vitals_runtime::RedisHandle;
use vitals_settings::modules_service::EnabledModules;
use vitals_settings::weight_phase::{self, WeightPhase};
use vitals_signals::{plan_steps_service, signals_service, timeline_service};
use vitals_weight::weight_service;

use crate::milestones_service;
use crate::util;

/// A week-over-week change is the difference of two 7-day means, so its noise is
/// the daily SD times sqrt(2/7), not the daily SD.
pub const WEEK_MEAN_SE: f64 = 0.534_522_486_452_449_5; // sqrt(2/7)
pub const WEIGHT_CHANGE_FLOOR_KG: f64 = 0.2;
pub const FEED_LIMIT: usize = 12;
pub const RECOVERY_KEYS: &[&str] = &["sleep_score", "hrv_avg", "body_battery_high"];
pub const FORECAST_HORIZON_DAYS: i64 = 730;

fn module_on(enabled: Option<&EnabledModules>, key: &str) -> bool {
    enabled.and_then(|em| em.get(key)).copied().unwrap_or(false)
}

/// `86.0 → "86"`, `86.13 → "86.1"` — no trailing-zero noise on screen.
pub fn num(value: Option<&Value>) -> String {
    let Some(raw) = value else {
        return String::new();
    };
    let Some(f) = util::as_f64(Some(raw)) else {
        return match raw {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    };
    decimal(&util::num_text(f))
}

fn num_f64(value: Option<f64>) -> String {
    match value {
        Some(v) => decimal(&util::num_text(v)),
        None => String::new(),
    }
}

/// `1316.5 → "1 317"` — halves round up, thousands grouped with a narrow
/// no-break space (U+202F).
pub fn whole(value: &Value) -> String {
    let Some(f) = util::as_f64(Some(value)) else {
        return match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    };
    let rounded = (f + 0.5).floor() as i64;
    let digits = rounded.abs().to_string();
    let mut grouped = String::new();
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            grouped.push('\u{202f}');
        }
        grouped.push(ch);
    }
    if rounded < 0 {
        format!("-{grouped}")
    } else {
        grouped
    }
}

fn whole_f64(value: f64) -> String {
    whole(&json!(value))
}

/// A delta always carries its sign, with a real minus (U+2212).
pub fn signed(value: Option<f64>) -> String {
    let Some(f) = value else {
        return String::new();
    };
    let rounded = util::round_to(f, 1);
    let text = if rounded > 0.0 {
        format!("+{}", util::fmt_g(rounded))
    } else {
        util::fmt_g(rounded).replace('-', "−")
    };
    decimal(&text)
}

fn mean(rows: &[&GarminDaily], key: &str) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0usize;
    for row in rows {
        let value = match key {
            "sleep_score" => row.sleep_score.map(|v| v as f64),
            "hrv_avg" => row.hrv_avg,
            "body_battery_high" => row.body_battery_high.map(|v| v as f64),
            _ => None,
        };
        if let Some(v) = value {
            sum += v;
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(sum / count as f64)
    }
}

/// Green/red for a change, blank when it is smaller than `floor` or there is no
/// floor to judge it by.
pub fn tone(delta: Option<f64>, key: &str, floor: Option<f64>) -> &'static str {
    let Some(delta) = delta else {
        return "";
    };
    if delta == 0.0 {
        return "";
    }
    let Some(floor) = floor else {
        return "";
    };
    if delta.abs() < floor {
        return "";
    }
    if RECOVERY_KEYS.contains(&key) {
        return if delta > 0.0 { "good" } else { "bad" };
    }
    if key == "weight" {
        return if delta < 0.0 { "good" } else { "bad" };
    }
    ""
}

/// `above your norm 85` / `below …` — or nothing when there is no norm/spread
/// or today is inside the corridor.
pub fn baseline_sub(value: Option<f64>, mean: Option<f64>, spread: Option<f64>) -> String {
    let side = vitals_notify::compose::norm_side(value, mean, spread);
    match side {
        None => String::new(),
        Some(side) => i18n::t(
            &format!("today.baseline_{side}"),
            &[("value", num_f64(mean))],
        ),
    }
}

/// The smallest week-over-week change worth a verdict, or `None` when there is
/// no basis to judge by.
pub fn change_floor(key: &str, spread: Option<f64>) -> Option<f64> {
    if key == "weight" {
        return Some(WEIGHT_CHANGE_FLOOR_KG);
    }
    spread.map(|s| s * WEEK_MEAN_SE)
}

/// An ISO string (what the brief's context carries) or a date, as a date.
pub fn as_date(value: &Value) -> Option<Date> {
    match value {
        Value::String(s) => parse_date(s.get(..10).unwrap_or(s)),
        other => other
            .as_str()
            .and_then(|s| parse_date(s.get(..10).unwrap_or(s))),
    }
}

/// His norm ± one standard deviation — the band a night is read against.
pub fn corridor(mean: Option<f64>, spread: Option<f64>) -> Option<Value> {
    let (mean, spread) = (mean?, spread?);
    Some(json!({
        "lo": util::round_to(mean - spread, 1),
        "hi": util::round_to(mean + spread, 1),
    }))
}

/// The day the present trend meets a "get below" goal, and how far that sits
/// from the deadline (positive: ahead of it).
pub fn forecast(
    series: &Value,
    target: f64,
    trend: Option<f64>,
    deadline: Option<Date>,
) -> Option<Value> {
    let trend = trend?;
    let ma = series.get("trend_ma")?.as_array()?;
    let last = ma.last()?;
    let level = util::as_f64(last.get("weight_kg"))?;
    let level_date = last.get("date").and_then(as_date)?;
    if level <= target {
        return None;
    }
    let lands = project_from_level(
        level,
        level_date,
        Some(trend / 7.0),
        target,
        FORECAST_HORIZON_DAYS,
    )?;
    Some(json!({
        "date": util::date_str(lands),
        "days_ahead": deadline.map(|d| i64::from((d - lands).get_days())),
    }))
}

fn raw_figure(key: &str, value: Value, extra: Map<String, Value>) -> Value {
    let mut map = Map::new();
    map.insert("key".to_string(), Value::String(key.to_string()));
    map.insert("value".to_string(), value);
    map.insert("tone".to_string(), Value::String(String::new()));
    map.insert("trend".to_string(), Value::Null);
    map.insert("baseline".to_string(), Value::Null);
    map.insert("baseline_sd".to_string(), Value::Null);
    map.insert("corridor".to_string(), Value::Null);
    map.insert("sleep_seconds".to_string(), Value::Null);
    map.insert("gained".to_string(), Value::Null);
    for (k, v) in extra {
        map.insert(k, v);
    }
    Value::Object(map)
}

/// A week-over-week row. `spread` is the daily SD of the metric.
pub fn raw_change(
    key: &str,
    domain_key: &str,
    before: f64,
    after: f64,
    spread: Option<f64>,
) -> Value {
    let tone = tone(Some(after - before), key, change_floor(key, spread));
    json!({
        "key": key,
        "domain_key": domain_key,
        "before": util::round_to(before, 2),
        "after": util::round_to(after, 2),
        "lo": Value::Null,
        "hi": Value::Null,
        "tone": tone,
    })
}

fn raw_feed(
    kind: &str,
    dot: &str,
    text: &str,
    detail: &str,
    time: &str,
    value: Option<f64>,
) -> Value {
    json!({
        "time": time,
        "kind": kind,
        "dot": dot,
        "text": text,
        "detail": detail,
        "value": value,
    })
}

// ── Phrasing, for the server-rendered page ──────────────────────────────────

fn phrase_figure(f: &Value) -> Value {
    let key = f.get("key").and_then(Value::as_str).unwrap_or_default();
    let value = util::as_f64(f.get("value"));
    let trend = util::as_f64(f.get("trend"));
    let (unit, sub) = if key == "weight" {
        (
            i18n::t("common.kg", &[]),
            match trend {
                Some(t) => i18n::t("today.trend_week", &[("value", signed(Some(t)))]),
                None => String::new(),
            },
        )
    } else if key == "calories" {
        let corridor = f.get("corridor");
        let sub = match corridor {
            Some(c) if !c.is_null() => {
                let lo = util::as_f64(c.get("lo"));
                let hi = util::as_f64(c.get("hi"));
                i18n::t(
                    "today.corridor",
                    &[("min", num_f64(lo)), ("max", num_f64(hi))],
                )
            }
            _ => String::new(),
        };
        (i18n::t("common.kcal", &[]), sub)
    } else {
        (
            String::new(),
            baseline_sub(
                value,
                util::as_f64(f.get("baseline")),
                util::as_f64(f.get("baseline_sd")),
            ),
        )
    };
    json!({
        "key": key,
        "value": value.map(|v| num_f64(Some(v))).unwrap_or_else(|| "—".to_string()),
        "unit": if value.is_some() { unit } else { String::new() },
        "tone": f.get("tone").cloned().unwrap_or_else(|| json!("")),
        "sub": sub,
    })
}

fn phrase_change(c: &Value) -> Value {
    let before = util::as_f64(c.get("before")).unwrap_or(0.0);
    let after = util::as_f64(c.get("after")).unwrap_or(0.0);
    let delta = util::round_to(after - before, 1);
    let key = c.get("key").and_then(Value::as_str).unwrap_or_default();
    let domain_key = c
        .get("domain_key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tone = c.get("tone").and_then(Value::as_str).unwrap_or_default();
    json!({
        "key": key,
        "domain_key": domain_key,
        "href": format!("/{domain_key}"),
        "sentence": i18n::t(
            "today.change_from_to",
            &[
                ("frm", num_f64(Some(before))),
                ("to", num_f64(Some(after))),
            ],
        ),
        "delta": signed(Some(delta)),
        "tone": tone,
    })
}

fn phrase_feed(row: &Value) -> Value {
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or_default();
    let mut text = row
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut detail = row
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let value = util::as_f64(row.get("value"));
    if kind == "meal" {
        detail = match value {
            Some(v) if v != 0.0 => i18n::t("today.src_meal", &[("value", num_f64(Some(v)))]),
            _ => i18n::t("nav.nutrition", &[]),
        };
    } else if kind == "signal" {
        detail = i18n::t("today.src_bot", &[]);
    } else if kind == "brief" {
        text = i18n::t("today.brief_sent", &[]);
        detail = i18n::t("today.src_proactive", &[]);
    }
    json!({
        "time": row.get("time").cloned().unwrap_or_else(|| json!("")),
        "dot": row.get("dot").cloned().unwrap_or_else(|| json!("")),
        "text": text,
        "detail": detail,
    })
}

fn phrase_goal(goal: Option<&Value>) -> Value {
    let Some(goal) = goal.filter(|g| !g.is_null() && g.is_object()) else {
        return Value::Null;
    };
    let start = util::as_f64(goal.get("start_kg")).unwrap_or(0.0);
    let current = util::as_f64(goal.get("current_kg")).unwrap_or(0.0);
    let target = util::as_f64(goal.get("target_kg")).unwrap_or(0.0);
    let done = start - current;
    let total = start - target;
    let mut pct = goal.get("pct").and_then(Value::as_i64);
    if pct.is_none() {
        pct = milestones_service::weight_goal_pct(Some(start), Some(current), Some(target));
    }
    json!({
        "name": goal.get("name").cloned().unwrap_or(Value::Null),
        "target": num_f64(Some(target)),
        "done": num_f64(Some(done)),
        "total": num_f64(Some(total)),
        "pct": pct.unwrap_or(0),
        "deadline": goal.get("deadline").cloned().unwrap_or(Value::Null),
    })
}

/// The day as values — everything the page renders and the React screen draws,
/// before any of it is phrased.
pub async fn collect(
    conn: &mut Conn,
    enabled_modules: Option<&EnabledModules>,
    weigh_ins: bool,
    redis: Option<&RedisHandle>,
) -> CoreResult<Value> {
    let _ = redis;
    let today = owner_today(conn).await?;
    let calendar_today = today_local();
    let cfg = CoreConfig::load().unwrap_or_else(|_| CoreConfig::defaults());

    let daily = garmin_service::list_daily(conn, garmin_service::NORM_WINDOW_DAYS + 1).await?;
    let ctx = brief::headline_context(conn, Some(today), Some(&daily)).await?;
    let weight = ctx.get("weight").cloned().unwrap_or(Value::Null);
    let garmin = ctx.get("garmin").cloned().unwrap_or(Value::Null);
    let baseline = garmin.get("baseline").cloned().unwrap_or_else(|| json!({}));
    let baseline_sd = garmin
        .get("baseline_sd")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let garmin_corridors = garmin.get("corridor").cloned().unwrap_or_else(|| json!({}));
    let series = weight_service::chart_series(conn, None, false, false, true, None).await?;

    let phase = weight_phase::get(conn).await?;

    // ── Key figures ─────────────────────────────────────────────────────────
    let trend = util::as_f64(weight.get("trend_kg_per_week"));
    let mut figures: Vec<Value> = Vec::new();
    figures.push(raw_figure(
        "weight",
        weight
            .get("latest_kg")
            .map(|v| json!(util::as_f64(Some(v))))
            .unwrap_or(Value::Null),
        Map::new(),
    ));
    if let Some(f) = figures.last_mut() {
        f["trend"] = json!(trend);
        if let WeightPhase::Maintain { min_kg, max_kg } = phase {
            f["corridor"] = json!({"lo": min_kg, "hi": max_kg});
        }
    }
    for key in RECOVERY_KEYS {
        let mut extra = Map::new();
        if *key == "sleep_score" {
            extra.insert(
                "sleep_seconds".to_string(),
                garmin.get("sleep_seconds").cloned().unwrap_or(Value::Null),
            );
        } else if *key == "body_battery_high" {
            extra.insert(
                "gained".to_string(),
                garmin
                    .get("body_battery_change")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        let value = garmin.get(*key).cloned().unwrap_or(Value::Null);
        let base = util::as_f64(baseline.get(*key));
        let spread = util::as_f64(baseline_sd.get(*key));
        // Preserve the original JSON number type (Python passes the value
        // through unchanged: integer scores stay integers, not 78.0).
        let figure_value = if value.is_number() {
            value
        } else {
            Value::Null
        };
        let mut figure = raw_figure(key, figure_value, extra);
        figure["baseline"] = base.map(|v| json!(v)).unwrap_or(Value::Null);
        figure["baseline_sd"] = spread.map(|v| json!(v)).unwrap_or(Value::Null);
        figure["corridor"] = garmin_corridors.get(*key).cloned().unwrap_or(Value::Null);
        figures.push(figure);
    }

    if phase.is_maintain() {
        figures.push(steps_figure(&daily, today));
        // The scale is not the news while the weight is held: recovery leads.
        figures.rotate_left(1);
    }

    let mut calories: Option<f64> = None;
    if module_on(enabled_modules, "nutrition") {
        let summary = nutrition_service::daily_summary(conn, today, &cfg).await?;
        let calories_value = summary
            .get("totals")
            .and_then(|t| t.get("calories"))
            .cloned()
            .unwrap_or(json!(0));
        calories = calories_value.as_f64();
        let goals = summary.get("goals").cloned().unwrap_or(Value::Null);
        let lo_value = goals.get("calories_min").cloned().unwrap_or(Value::Null);
        let hi_value = goals.get("calories_max").cloned().unwrap_or(Value::Null);
        let lo = lo_value.as_f64();
        let hi = hi_value.as_f64();
        let tone = if hi.is_some_and(|h| calories.unwrap_or(0.0) > h) {
            "warn"
        } else {
            ""
        };
        let corridor = match (lo, hi) {
            (Some(_), Some(_)) => Some(json!({"lo": lo_value, "hi": hi_value})),
            _ => None,
        };
        let mut figure = raw_figure("calories", calories_value, Map::new());
        figure["tone"] = json!(tone);
        figure["corridor"] = corridor.unwrap_or(Value::Null);
        figures.push(figure);
    }

    // ── What changed this week ──────────────────────────────────────────────
    let mut changes: Vec<Value> = Vec::new();
    let ma7 = util::as_f64(weight.get("ma7_kg"));
    let weekly_delta = util::as_f64(series.get("weekly_delta"));
    if let (Some(ma7), Some(weekly_delta)) = (ma7, weekly_delta) {
        changes.push(raw_change(
            "weight",
            "weight",
            ma7 - weekly_delta,
            ma7,
            None,
        ));
        if phase.is_maintain() {
            if let Some(row) = changes.last_mut() {
                row["tone"] = json!(weight_service::weight_change_tone(
                    &phase,
                    Some(ma7),
                    Some(weekly_delta),
                ));
            }
        }
    }

    let this_week: Vec<&GarminDaily> = daily
        .iter()
        .filter(|r| (0..7).contains(&(calendar_today - r.date).get_days()))
        .collect();
    let last_week: Vec<&GarminDaily> = daily
        .iter()
        .filter(|r| (7..14).contains(&(calendar_today - r.date).get_days()))
        .collect();
    for key in RECOVERY_KEYS {
        let now = mean(&this_week, key);
        let before = mean(&last_week, key);
        if let (Some(now), Some(before)) = (now, before) {
            changes.push(raw_change(
                key,
                "garmin",
                before,
                now,
                util::as_f64(baseline_sd.get(*key)),
            ));
        }
    }

    if module_on(enabled_modules, "nutrition") {
        let this_cal = nutrition_service::nutrition_summary(
            conn,
            calendar_today - 6.days(),
            calendar_today,
            &cfg,
        )
        .await?;
        let last_cal = nutrition_service::nutrition_summary(
            conn,
            calendar_today - 13.days(),
            calendar_today - 7.days(),
            &cfg,
        )
        .await?;
        let this_days = this_cal
            .get("days_with_logs")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let last_days = last_cal
            .get("days_with_logs")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if this_days > 0 && last_days > 0 {
            let this_total = this_cal
                .get("totals")
                .and_then(|t| t.get("calories"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let last_total = last_cal
                .get("totals")
                .and_then(|t| t.get("calories"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            changes.push(raw_change(
                "calories",
                "nutrition",
                last_total / last_days as f64,
                this_total / this_days as f64,
                None,
            ));
        }
    }

    // ── The day's feed ──────────────────────────────────────────────────────
    let mut feed: Vec<Value> = Vec::new();
    if module_on(enabled_modules, "timeline") {
        for e in timeline_service::list_events(conn, None, Some(today), Some(today), 200).await? {
            feed.push(raw_feed(
                "event",
                if e.source == "manual" { "good" } else { "cool" },
                &e.title,
                e.detail.as_deref().unwrap_or(""),
                "",
                None,
            ));
        }
    }
    if module_on(enabled_modules, "nutrition") {
        for meal in nutrition_service::list_meals_for_date(conn, today).await? {
            feed.push(raw_feed(
                "meal",
                "good",
                &meal.name,
                "",
                meal.eaten_at
                    .map(|t| t.strftime("%H:%M").to_string())
                    .unwrap_or_default()
                    .as_str(),
                meal.calories,
            ));
        }
    }
    if module_on(enabled_modules, "signals") {
        for s in
            signals_service::list_signals(conn, None, None, Some(today), Some(today), false, 200)
                .await?
        {
            feed.push(raw_feed(
                "signal",
                "violet",
                s.note.as_deref().unwrap_or(&s.key),
                "",
                s.at_time
                    .map(|t| t.strftime("%H:%M").to_string())
                    .unwrap_or_default()
                    .as_str(),
                s.value_num,
            ));
        }
    }
    if weigh_ins {
        if let Some(weigh_in) = weight_service::get_active_weight(conn, calendar_today).await? {
            feed.push(raw_feed(
                "weight",
                "good",
                "",
                "",
                "",
                Some(weigh_in.weight_kg),
            ));
        }
    }

    // ── The narrative ───────────────────────────────────────────────────────
    let digest = vitals_proactive::digest_service::latest_digest(conn, "daily_brief").await?;
    let brief_prose = match &digest {
        Some(row) if row.date == today => prose_from(row),
        _ => String::new(),
    };
    let (narrative, narrative_source) = if !brief_prose.is_empty() {
        feed.push(raw_feed("brief", "amber", "", "", "", None));
        (brief_prose, "digest")
    } else {
        (fallback_narrative(&ctx, calories), "computed")
    };

    feed.sort_by_key(|row| {
        row.get("time")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("99:99")
            .to_string()
    });
    feed.truncate(FEED_LIMIT);

    // ── Needs attention ─────────────────────────────────────────────────────
    let rank = |severity: &str| -> i64 {
        match severity {
            "block" => 0,
            "warn" => 1,
            "info" => 2,
            "note" => 3,
            _ => 99,
        }
    };
    let mut attention: Vec<Value> = Vec::new();
    for alert in vitals_core::alerts_service::list_active(conn, None).await? {
        attention.push(json!({
            "severity": alert.str("severity").unwrap_or_default(),
            "message": alert.str("message").unwrap_or_default(),
            "domain": alert.opt_str("domain"),
        }));
    }
    if let Some(advice) = garmin.get("advice").and_then(Value::as_str) {
        if !advice.is_empty() {
            attention.push(json!({
                "severity": Severity::Note.as_str(),
                "message": advice,
                "domain": "garmin",
            }));
        }
    }
    let held_at = ma7.or_else(|| util::as_f64(weight.get("latest_kg")));
    if let Some(note) = corridor_note(&phase, held_at) {
        attention.push(json!({
            "severity": Severity::Info.as_str(),
            "message": note,
            "domain": "weight",
        }));
    }
    attention.sort_by_key(|item| {
        rank(
            item.get("severity")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    });

    let latest_kg = util::as_f64(weight.get("latest_kg"));
    let latest_date = weight.get("latest_date").and_then(as_date);
    let latest_weight = match (latest_kg, latest_date) {
        (Some(kg), Some(date)) => Some(json!({"kg": kg, "date": util::date_str(date)})),
        _ => None,
    };

    // A goal to lose more is on hold while the weight is held.
    let goal = if phase.is_maintain() {
        Value::Null
    } else {
        goal(conn, &series, trend, today).await?
    };
    let steps: Vec<Value> = plan_steps_service::agenda(conn, today)
        .await?
        .iter()
        .map(|view| view.to_json(today))
        .collect();

    Ok(json!({
        "date": util::date_str(today),
        "now": vitals_core::timeutils::format_iso_dt(now_local(), false, true),
        "narrative": narrative,
        "narrative_source": narrative_source,
        "sync": sync_rows(&ctx, enabled_modules),
        "figures": figures,
        "changes": changes.into_iter().take(4).collect::<Vec<_>>(),
        "feed": feed,
        "attention": attention,
        "goal": goal,
        "phase": phase_view(&phase, held_at),
        "steps": steps,
        "latest_weight": latest_weight,
    }))
}

/// Today's steps so far, against the mean of the last seven finished days.
fn steps_figure(daily: &[GarminDaily], today: Date) -> Value {
    let now = daily.iter().find(|r| r.date == today).and_then(|r| r.steps);
    let week: Vec<f64> = daily
        .iter()
        .filter(|r| (1..=7).contains(&(today - r.date).get_days()))
        .filter_map(|r| r.steps.map(|v| v as f64))
        .collect();
    let mut figure = raw_figure("steps", json!(now), Map::new());
    if !week.is_empty() {
        let mean = week.iter().sum::<f64>() / week.len() as f64;
        figure["baseline"] = json!(mean.round());
    }
    figure
}

/// The corridor and where the weekly mean sits in it, or null on the way to a goal.
fn phase_view(phase: &WeightPhase, kg: Option<f64>) -> Value {
    let WeightPhase::Maintain { min_kg, max_kg } = *phase else {
        return Value::Null;
    };
    json!({
        "mode": weight_phase::MODE_MAINTAIN,
        "min_kg": min_kg,
        "max_kg": max_kg,
        "average_kg": kg.map(|v| util::round_to(v, 2)),
        "status": kg.and_then(|v| phase.status(v)),
    })
}

/// Leaving the corridor is worth a line; sitting in it is not.
fn corridor_note(phase: &WeightPhase, kg: Option<f64>) -> Option<String> {
    let WeightPhase::Maintain { min_kg, max_kg } = *phase else {
        return None;
    };
    let kg = kg?;
    let key = match phase.status(kg)? {
        "above" => "today.corridor_above",
        "below" => "today.corridor_below",
        _ => return None,
    };
    Some(i18n::t(
        key,
        &[
            ("value", num_f64(Some(util::round_to(kg, 1)))),
            ("min", num_f64(Some(min_kg))),
            ("max", num_f64(Some(max_kg))),
        ],
    ))
}

/// Everything `today/index.html` renders, as one plain dict.
pub async fn build(conn: &mut Conn, enabled_modules: Option<&EnabledModules>) -> CoreResult<Value> {
    let data = collect(conn, enabled_modules, false, None).await?;
    let latest = data.get("latest_weight").cloned().unwrap_or(Value::Null);
    let sync: Vec<Value> = data
        .get("sync")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|s| {
                    json!({
                        "label": s.get("source").cloned().unwrap_or(Value::Null),
                        "date": s.get("date").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let figures: Vec<Value> = data
        .get("figures")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(phrase_figure).collect())
        .unwrap_or_default();
    let changes: Vec<Value> = data
        .get("changes")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(phrase_change).collect())
        .unwrap_or_default();
    let feed: Vec<Value> = data
        .get("feed")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(phrase_feed).collect())
        .unwrap_or_default();
    let attention: Vec<Value> = data
        .get("attention")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|a| {
                    json!({
                        "severity": a.get("severity").cloned().unwrap_or(Value::Null),
                        "message": a.get("message").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let time = data
        .get("now")
        .and_then(Value::as_str)
        .and_then(parse_datetime)
        .map(|dt| dt.strftime("%H:%M").to_string())
        .unwrap_or_default();
    Ok(json!({
        "date": data.get("date").cloned().unwrap_or(Value::Null),
        "time": time,
        "narrative": data.get("narrative").cloned().unwrap_or(Value::Null),
        "narrative_source": data.get("narrative_source").cloned().unwrap_or(Value::Null),
        "sync": sync,
        "figures": figures,
        "changes": changes,
        "feed": feed,
        "attention": attention,
        "goal": phrase_goal(data.get("goal")),
        "latest_weight": if latest.is_null() {
            Value::Null
        } else {
            latest.get("kg").cloned().unwrap_or(Value::Null)
        },
    }))
}

/// The model's paragraph out of a stored brief — preferring the structured
/// `rendered_narrative` stored in `context_json`, falling back to header-block
/// splitting for older rows.
pub fn prose_from(row: &vitals_proactive::digest_service::WeeklyDigest) -> String {
    if row.model.as_deref().filter(|m| !m.is_empty()).is_none() {
        return String::new();
    }
    let ctx = row.context_json.clone().unwrap_or_else(|| json!({}));
    if let Some(stored) = ctx
        .get("rendered_narrative")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return stored.to_string();
    }
    let mut lead = vitals_notify::compose::header_blocks(&ctx).len();
    if day_plan::day_block(ctx.get("day")).is_some() {
        lead += 1;
    }
    let parts: Vec<&str> = row.content.split("\n\n").collect();
    if lead >= parts.len() {
        return String::new();
    }
    parts[lead..].join("\n\n").trim().to_string()
}

/// The sentence for a morning the model never wrote about.
pub fn fallback_narrative(ctx: &Value, calories: Option<f64>) -> String {
    let weight = ctx.get("weight").cloned().unwrap_or(Value::Null);
    let garmin = ctx.get("garmin").cloned().unwrap_or(Value::Null);
    let mut parts: Vec<String> = Vec::new();
    if let Some(latest_kg) = util::as_f64(weight.get("latest_kg")) {
        let mut said = i18n::t("today.said_weight", &[("value", num_f64(Some(latest_kg)))]);
        let latest = weight.get("latest_date").and_then(as_date);
        let age = latest
            .map(|d| i64::from((today_local() - d).get_days()))
            .unwrap_or(0);
        if age == 1 {
            said.push_str(&format!(
                " ({})",
                i18n::t("app.yesterday_word", &[]).to_lowercase()
            ));
        } else if age > 1 {
            said.push_str(&format!(
                " ({})",
                i18n::t("app.rail.days_ago", &[("n", age.to_string())])
            ));
        }
        parts.push(said);
    }
    if let Some(trend) = util::as_f64(weight.get("trend_kg_per_week")) {
        parts.push(i18n::t(
            "today.said_trend",
            &[("value", signed(Some(trend)))],
        ));
    }
    for key in ["sleep_score", "hrv_avg"] {
        if let Some(value) = util::as_f64(garmin.get(key)) {
            parts.push(i18n::t(
                &format!("today.said_{key}"),
                &[("value", num_f64(Some(value)))],
            ));
        }
    }
    if let Some(calories) = calories.filter(|c| *c != 0.0) {
        parts.push(i18n::t(
            "today.said_calories",
            &[("value", whole_f64(calories))],
        ));
    }
    if parts.is_empty() {
        i18n::t("today.said_nothing", &[])
    } else {
        format!("{}.", parts.join(", "))
    }
}

fn sync_rows(ctx: &Value, enabled_modules: Option<&EnabledModules>) -> Vec<Value> {
    let mut rows = Vec::new();
    if let Some(garmin_date) = ctx
        .get("garmin")
        .and_then(|g| g.get("date"))
        .cloned()
        .filter(|v| !v.is_null())
    {
        rows.push(json!({
            "source": "Garmin",
            "date": garmin_date.as_str().map(str::to_string).unwrap_or_default(),
        }));
    }
    if module_on(enabled_modules, "hevy") {
        if let Some(last) = ctx
            .get("hevy")
            .and_then(|h| h.get("last_workout"))
            .cloned()
            .filter(|v| !v.is_null())
        {
            rows.push(json!({
                "source": "Hevy",
                "date": last.as_str().map(str::to_string).unwrap_or_default(),
            }));
        }
    }
    rows
}

/// The first weight goal, with where he started, where he is and where it lands.
async fn goal(
    conn: &mut Conn,
    series: &Value,
    trend: Option<f64>,
    today: Date,
) -> CoreResult<Value> {
    let _ = today;
    let start = series
        .get("raw")
        .and_then(Value::as_array)
        .and_then(|raw| raw.first())
        .and_then(|p| util::as_f64(p.get("weight_kg")));
    let Some(start) = start else {
        return Ok(Value::Null);
    };
    for card in milestones_service::dashboard_cards(conn).await? {
        if card.get("domain").and_then(Value::as_str) != Some("weight") {
            continue;
        }
        let Some(current) = util::as_f64(card.get("current")) else {
            continue;
        };
        if card.get("status").and_then(Value::as_str) != Some("active") {
            continue;
        }
        let Some(target) = util::as_f64(card.get("target_value")) else {
            continue;
        };
        if let Some(remaining) = util::as_f64(card.get("remaining")) {
            let loss_reached = start > target && remaining <= 0.0;
            let gain_reached = start < target && remaining >= 0.0;
            if loss_reached || gain_reached {
                continue;
            }
        }
        let Some(pct) =
            milestones_service::weight_goal_pct(Some(start), Some(current), Some(target))
        else {
            continue;
        };
        let deadline = card.get("deadline").and_then(as_date);
        let fc = forecast(series, target, trend, deadline);
        return Ok(json!({
            "name": card.get("name").cloned().unwrap_or(Value::Null),
            "start_kg": start,
            "current_kg": current,
            "target_kg": target,
            "pct": pct,
            "deadline": deadline.map(util::date_str),
            "forecast": fc.unwrap_or(Value::Null),
        }));
    }
    Ok(Value::Null)
}
