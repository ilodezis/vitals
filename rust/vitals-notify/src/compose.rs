//! Message composition: a message is a list of blocks; text happens once, at
//! the very end.
//!
//! Deterministic blocks are built here by code from the cross-domain context.
//! The model contributes at most one block — the interpretation — appended by
//! callers.

use crate::format::{is_truthy, py_g, value_as_f64};
use jiff::civil::{Date, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use vitals_core::timeutils::today_local;

// Block kinds (also the priority ladder below).
pub const KIND_GARMIN: &str = "garmin";
pub const KIND_ENVIRONMENT: &str = "environment"; // last night's bedroom air
pub const KIND_YESTERDAY: &str = "yesterday"; // yesterday's final activity
pub const KIND_WEIGHT: &str = "weight";
pub const KIND_DAY: &str = "day"; // what kind of day it is — see `day_plan`
pub const KIND_ASK: &str = "ask"; // a question to the owner, answered in free text
pub const KIND_NARRATIVE: &str = "narrative";

// Protocol stays out of the brief entirely: no doses, no compounds, no
// injection schedule, no supplements.
pub const PROTOCOL_KEYS: &[&str] = &["glp1", "hrt", "supplements"];

// How stale the newest Garmin row may be and still count as "there is data".
pub const FRESH_DAYS: i64 = 1;

pub const RECOVERY_KEYS: &[&str] = &["sleep_score", "hrv_avg", "resting_hr", "body_battery_high"];

// What a personal norm is computed for: the recovery four plus SpO2.
pub const BASELINE_KEYS: &[&str] = &[
    "sleep_score",
    "hrv_avg",
    "resting_hr",
    "body_battery_high",
    "spo2_lowest",
];

// Any one of these present means Garmin has closed and scored last night.
pub const NIGHT_SCORED_KEYS: &[&str] = &["sleep_score", "sleep_seconds", "sleep_end"];

// Everything on a day row that is derived from the night.
const NIGHT_KEYS: &[&str] = &[
    "sleep_score",
    "hrv_avg",
    "resting_hr",
    "body_battery_high",
    "spo2_lowest",
    "body_battery_change",
    "breathing_disruption",
    "training_readiness",
    "advice",
];

pub const LINE_NIGHT_PENDING: &str = "Ночь ещё не размечена — цифр восстановления за сегодня нет.";

// A number is "off his norm" when it sits more than this many of his own standard
// deviations from his own fortnight's mean.
pub const NORM_CORRIDOR_SD: f64 = 1.0;

// Relative share of a day's steps the evening recap may trail by before the brief
// says so; has nothing to do with the norm above.
const STEPS_GAP_SHARE: f64 = 0.05;
// The fewest steps the final count must add over the evening recap's before the
// brief mentions the recap was short.
const EVENING_GAP_STEPS: f64 = 200.0;

// When last night's air is called off in the header line.
const CO2_MINUTES_NOTABLE: f64 = 30.0;
const CO2_ABOVE_BASELINE: f64 = 0.25;
const CO2_BASELINE_PRINTED: f64 = 0.10;

/// One piece of a message. `priority` orders the render, low first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub kind: String,
    pub text: String,
    pub priority: i32,
}

impl Block {
    pub fn new(kind: impl Into<String>, text: impl Into<String>, priority: i32) -> Self {
        Self {
            kind: kind.into(),
            text: text.into(),
            priority,
        }
    }
}

/// Blocks → the string that actually gets sent. The only place text is joined.
pub fn render(blocks: &[Block]) -> String {
    let mut ordered: Vec<&Block> = blocks.iter().collect();
    ordered.sort_by_key(|block| block.priority);
    ordered
        .iter()
        .map(|block| block.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The brief's view of the context — everything except the protocol.
pub fn strip_protocol(ctx: &Value) -> Value {
    let Some(source) = ctx.as_object() else {
        return ctx.clone();
    };
    let mut out = Map::new();
    for (key, value) in source {
        if !PROTOCOL_KEYS.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        }
    }
    let coverage = match out.get("coverage") {
        Some(Value::Object(map)) => Some(Value::Object(
            map.iter()
                .filter(|(key, _)| !PROTOCOL_KEYS.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        )),
        _ => None,
    };
    if let Some(coverage) = coverage {
        out.insert("coverage".to_string(), coverage);
    }
    let alerts = filtered_rows_or_null(&out, "alerts");
    if let Some(alerts) = alerts {
        out.insert("alerts".to_string(), alerts);
    }
    let timeline = filtered_rows_or_null(&out, "timeline");
    if let Some(timeline) = timeline {
        out.insert("timeline".to_string(), timeline);
    }
    let milestones = match out.get("milestones") {
        Some(Value::Array(rows)) => Some(Value::Array(
            rows.iter()
                .filter(|row| !is_protocol_domain(row))
                .cloned()
                .collect(),
        )),
        _ => None,
    };
    if let Some(milestones) = milestones {
        out.insert("milestones".to_string(), milestones);
    }
    Value::Object(out)
}

fn filtered_rows_or_null(out: &Map<String, Value>, key: &str) -> Option<Value> {
    match out.get(key) {
        Some(Value::Array(rows)) => {
            let filtered: Vec<Value> = rows
                .iter()
                .filter(|row| !is_protocol_domain(row))
                .cloned()
                .collect();
            Some(if filtered.is_empty() {
                Value::Null
            } else {
                Value::Array(filtered)
            })
        }
        _ => None,
    }
}

fn is_protocol_domain(row: &Value) -> bool {
    row.get("domain")
        .and_then(Value::as_str)
        .map(|domain| PROTOCOL_KEYS.contains(&domain))
        .unwrap_or(false)
}

fn as_map<'a>(value: Option<&'a Value>, empty: &'a Map<String, Value>) -> &'a Map<String, Value> {
    value.and_then(Value::as_object).unwrap_or(empty)
}

fn non_null<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|value| !value.is_null())
}

/// Nothing anywhere → there is no brief worth sending.
pub fn is_empty_day(ctx: &Value, on_date: Date, nutrition_logged_today: bool) -> bool {
    let empty = Map::new();
    let ctx_obj = as_map(Some(ctx), &empty);
    let garmin = as_map(ctx_obj.get("garmin"), &empty);
    if is_fresh_value(garmin.get("date"), on_date)
        && RECOVERY_KEYS
            .iter()
            .any(|key| non_null(garmin, key).is_some())
    {
        return false;
    }
    let weight = as_map(ctx_obj.get("weight"), &empty);
    if non_null(weight, "latest_kg").is_some() && is_fresh_value(weight.get("latest_date"), on_date)
    {
        return false;
    }
    let hevy = as_map(ctx_obj.get("hevy"), &empty);
    let has_workouts = hevy.get("total_workouts").map(is_truthy).unwrap_or(false);
    let has_signals = ctx_obj.get("signals").map(is_truthy).unwrap_or(false);
    !(has_workouts || nutrition_logged_today || has_signals)
}

/// Today's Garmin row is here, but last night has not been scored yet.
pub fn night_pending(ctx: &Value, on_date: Date) -> bool {
    let empty = Map::new();
    let ctx_obj = as_map(Some(ctx), &empty);
    let garmin = as_map(ctx_obj.get("garmin"), &empty);
    let iso = on_date.strftime("%Y-%m-%d").to_string();
    if garmin.get("date").and_then(Value::as_str) != Some(iso.as_str()) {
        return false;
    }
    NIGHT_SCORED_KEYS
        .iter()
        .all(|key| garmin.get(*key).map(Value::is_null).unwrap_or(true))
}

/// Blank every night-derived number and mark the context as such.
pub fn drop_unscored_night(ctx: &Value) -> Value {
    let mut out = ctx.as_object().cloned().unwrap_or_default();
    let empty = Map::new();
    let ctx_obj = as_map(Some(ctx), &empty);
    let mut garmin = ctx_obj
        .get("garmin")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    garmin.insert("night_pending".to_string(), Value::Bool(true));
    for key in NIGHT_KEYS {
        garmin.insert((*key).to_string(), Value::Null);
    }
    out.insert("garmin".to_string(), Value::Object(garmin));
    Value::Object(out)
}

fn parse_date_value(value: &Value) -> Option<Date> {
    let text = value.as_str()?;
    Date::strptime("%Y-%m-%d", text.trim()).ok()
}

fn is_fresh_value(value: Option<&Value>, on_date: Date) -> bool {
    let Some(parsed) = value.and_then(parse_date_value) else {
        return false;
    };
    let diff = (on_date - parsed).get_days() as i64;
    (0..=FRESH_DAYS).contains(&diff)
}

/// An "N days ago" suffix (in Russian, like the rest of the brief) after a
/// weight that is not today's; "" for today's.
pub fn weight_age_suffix(latest_date: Option<&str>, on_date: Option<Date>) -> String {
    let Some(text) = latest_date else {
        return String::new();
    };
    let Ok(parsed) = Date::strptime("%Y-%m-%d", text.trim()) else {
        return String::new();
    };
    let days = (on_date.unwrap_or_else(today_local) - parsed).get_days() as i64;
    if days <= 0 {
        String::new()
    } else if days == 1 {
        " (вчера)".to_string()
    } else {
        format!(" ({days} дн назад)")
    }
}

/// The deterministic header: recovery numbers, then weight and its trend.
pub fn header_blocks(ctx: &Value) -> Vec<Block> {
    header_blocks_on(ctx, None)
}

/// [`header_blocks`] evaluated against an explicit calendar date so delayed
/// post-midnight ticks compute the right weight age suffix.
pub fn header_blocks_on(ctx: &Value, on_date: Option<Date>) -> Vec<Block> {
    let mut blocks = Vec::new();
    let empty = Map::new();
    let ctx_obj = as_map(Some(ctx), &empty);

    let garmin = as_map(ctx_obj.get("garmin"), &empty);
    let baseline = as_map(garmin.get("baseline"), &empty);
    let spreads = as_map(garmin.get("baseline_sd"), &empty);
    let labels = [
        ("sleep_score", "Сон"),
        ("hrv_avg", "HRV"),
        ("resting_hr", "Пульс покоя"),
        ("body_battery_high", "Body Battery"),
    ];
    let mut parts: Vec<String> = Vec::new();
    for (key, label) in labels {
        if let Some(value) = non_null(garmin, key) {
            parts.push(format!(
                "{label} {}{}",
                num_text(value),
                vs_baseline(value, non_null(baseline, key), non_null(spreads, key))
            ));
        }
    }
    // How long and when he actually slept — the score alone hides a short night.
    let sleep = sleep_span(garmin);
    if !sleep.is_empty() {
        if non_null(garmin, "sleep_score").is_some() {
            if let Some(first) = parts.first_mut() {
                first.push_str(", ");
                first.push_str(&sleep);
            }
        } else {
            parts.insert(0, format!("Сон {sleep}"));
        }
    }
    if !parts.is_empty() {
        blocks.push(Block::new(KIND_GARMIN, parts.join(" · "), 10));
    } else if garmin.get("night_pending").map(is_truthy).unwrap_or(false) {
        blocks.push(Block::new(KIND_GARMIN, LINE_NIGHT_PENDING, 10));
    }

    if let Some(environment) = environment_block(ctx_obj.get("environment")) {
        blocks.push(environment);
    }
    if let Some(yesterday) = yesterday_block(ctx_obj.get("yesterday")) {
        blocks.push(yesterday);
    }

    let weight = as_map(ctx_obj.get("weight"), &empty);
    let mut wparts: Vec<String> = Vec::new();
    if let Some(kg) = non_null(weight, "latest_kg") {
        wparts.push(format!(
            "Вес {} кг{}",
            num_text(kg),
            weight_age_suffix(weight.get("latest_date").and_then(Value::as_str), on_date)
        ));
    }
    let slope_val = non_null(weight, "trend_kg_per_week");
    let slope = slope_val.and_then(value_as_f64);
    if let Some(slope) = slope {
        wparts.push(format!("тренд {slope:+.2} кг/нед"));
    }
    if !wparts.is_empty() {
        let phase = as_map(weight.get("phase"), &empty);
        if let (Some(min_kg), Some(max_kg)) = (non_null(phase, "min_kg"), non_null(phase, "max_kg"))
        {
            wparts.push(format!("держим {}–{}", num_text(min_kg), num_text(max_kg)));
        }
        let mut line = wparts.join(" · ");
        // A noise marker means the scale is lying in a known direction, so the
        // trend must never be printed bare next to it.
        let marker = weight
            .get("noise_markers")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .filter(|marker| is_truthy(marker));
        if let Some(marker) = marker {
            if slope.is_some() {
                let reason = marker
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                line.push_str("\n⚠️ тренд зашумлён");
                if !reason.is_empty() {
                    line.push_str(&format!(": {reason}"));
                }
            }
        }
        blocks.push(Block::new(KIND_WEIGHT, line, 20));
    }

    blocks
}

fn sleep_span(garmin: &Map<String, Value>) -> String {
    let seconds = non_null(garmin, "sleep_seconds").and_then(value_as_f64);
    let mut text = match seconds {
        Some(seconds) if seconds != 0.0 => duration_text(seconds / 60.0),
        _ => String::new(),
    };
    let start = clock(non_null(garmin, "sleep_start"));
    let end = clock(non_null(garmin, "sleep_end"));
    if let (Some(start), Some(end)) = (start, end) {
        if !start.is_empty() && !end.is_empty() {
            let window = format!("{start}–{end}");
            text = if text.is_empty() {
                window
            } else {
                format!("{text} ({window})")
            };
        }
    }
    text
}

fn clock(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    // Keep the wall-clock time as written, even when the ISO string carries a
    // UTC offset (Python's `datetime.fromisoformat(...).strftime("%H:%M")`).
    let time_part = match text.split_once('T').or_else(|| text.split_once(' ')) {
        Some((_, rest)) => rest,
        None => {
            if Date::strptime("%Y-%m-%d", text).is_ok() {
                return Some("00:00".to_string());
            }
            text
        }
    };
    let hhmm = time_part.get(..5)?;
    if hhmm.as_bytes().get(2) != Some(&b':') {
        return None;
    }
    Time::strptime("%H:%M", hhmm).ok()?;
    Some(hhmm.to_string())
}

/// Last night's bedroom air — one line whenever the station saw the night.
pub fn environment_block(night: Option<&Value>) -> Option<Block> {
    let night = night?;
    if !is_truthy(night) {
        return None;
    }
    let night_obj = night.as_object()?;
    let empty = Map::new();
    let co2 = as_map(night_obj.get("co2"), &empty);
    let temp = as_map(night_obj.get("temperature"), &empty);
    let thresholds = as_map(night_obj.get("thresholds"), &empty);
    let baseline = as_map(night_obj.get("baseline"), &empty);

    let mut parts: Vec<String> = Vec::new();
    let median_val = non_null(co2, "median");
    let median_num = median_val.and_then(value_as_f64);
    let usual_val = non_null(baseline, "co2_median");
    let usual_num = usual_val.and_then(value_as_f64);
    let usual_truthy = usual_num.map(|value| value != 0.0).unwrap_or(false);
    let above_warn = co2
        .get("minutes_above_warn")
        .and_then(value_as_f64)
        .unwrap_or(0.0);
    let above_usual = match (median_num, usual_num) {
        (Some(median), Some(usual)) if usual != 0.0 => {
            (median - usual) / usual >= CO2_ABOVE_BASELINE
        }
        _ => false,
    };
    if above_warn >= CO2_MINUTES_NOTABLE || above_usual {
        let mut co2_parts: Vec<String> = Vec::new();
        if above_warn >= CO2_MINUTES_NOTABLE {
            if let Some(warn) = non_null(thresholds, "co2_warn") {
                co2_parts.push(format!(
                    "CO₂ выше {} — {}",
                    num_text(warn),
                    duration_text(above_warn)
                ));
            }
        }
        if let Some(median_val) = median_val {
            let mut text = format!("медиана {}", num_text(median_val));
            if usual_truthy {
                if let (Some(median), Some(usual)) = (median_num, usual_num) {
                    if ((median - usual) / usual).abs() >= CO2_BASELINE_PRINTED {
                        if let Some(usual_val) = usual_val {
                            text.push_str(&format!(" (обычно {})", num_text(usual_val)));
                        }
                    }
                }
            }
            if co2_parts.is_empty() {
                co2_parts.push(format!("CO₂ {text}"));
            } else {
                co2_parts.push(text);
            }
        }
        parts.push(co2_parts.join(", "));
    } else if let Some(median_val) = median_val {
        parts.push(format!("CO₂ медиана {}", num_text(median_val)));
    }

    let mean_val = non_null(temp, "mean");
    let low_val = non_null(thresholds, "temp_sleep_min");
    let high_val = non_null(thresholds, "temp_sleep_max");
    if let Some(mean_val) = mean_val {
        if let Some(mean) = value_as_f64(mean_val) {
            let range = match (low_val, high_val) {
                (Some(low_val), Some(high_val)) => {
                    match (value_as_f64(low_val), value_as_f64(high_val)) {
                        (Some(low), Some(high)) => Some((low, high, low_val, high_val)),
                        _ => None,
                    }
                }
                _ => None,
            };
            let mut named = false;
            if let Some((low, high, low_val, high_val)) = range {
                let out_of_range = !(low <= mean && mean <= high);
                if out_of_range {
                    let side = if mean > high { "выше" } else { "ниже" };
                    parts.push(format!(
                        "{} °C — {} твоих {}–{}",
                        format_decimal(mean),
                        side,
                        num_text(low_val),
                        num_text(high_val)
                    ));
                    named = true;
                }
            }
            if !named {
                parts.push(format!("{} °C", format_decimal(mean)));
            }
        }
    }

    let humidity = night_obj
        .get("humidity")
        .and_then(Value::as_object)
        .and_then(|humidity| humidity.get("mean"))
        .filter(|value| !value.is_null());
    if let Some(humidity) = humidity.and_then(value_as_f64) {
        parts.push(format!("влажность {}%", py_g(humidity.round_ties_even())));
    }

    if parts.is_empty() {
        return None;
    }
    Some(Block::new(
        KIND_ENVIRONMENT,
        format!("Спальня ночью: {}", parts.join(" · ")),
        15,
    ))
}

/// `Вчера: 5024 шагов · 1036 ккал актив (вечером было 3466)`.
pub fn yesterday_block(day: Option<&Value>) -> Option<Block> {
    let day = day?;
    if !is_truthy(day) {
        return None;
    }
    let day_obj = day.as_object()?;
    let mut parts: Vec<String> = Vec::new();
    let steps = non_null(day_obj, "steps");
    let active = non_null(day_obj, "active_calories");
    let intensity = non_null(day_obj, "intensity_minutes");
    if let Some(steps) = steps {
        parts.push(format!("{} шагов", num_text(steps)));
    }
    if let Some(active) = active {
        parts.push(format!("{} ккал актив", num_text(active)));
    }
    if let Some(intensity) = intensity {
        if is_truthy(intensity) {
            parts.push(format!("{} мин интенсивности", num_text(intensity)));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut line = format!("Вчера: {}", parts.join(" · "));
    let evening = non_null(day_obj, "evening_steps");
    if let (Some(steps_val), Some(evening_val)) = (steps, evening) {
        if let (Some(steps), Some(evening)) = (value_as_f64(steps_val), value_as_f64(evening_val)) {
            if steps - evening >= EVENING_GAP_STEPS.max(steps * STEPS_GAP_SHARE) {
                line.push_str(&format!(" (вечером было {})", num_text(evening_val)));
            }
        }
    }
    Some(Block::new(KIND_YESTERDAY, line, 17))
}

/// `190 → "3 ч 10 мин"`, `40 → "40 мин"`.
pub fn duration_text(minutes: f64) -> String {
    let total = minutes.round_ties_even() as i64;
    let hours = total / 60;
    let rest = total % 60;
    if hours == 0 {
        format!("{rest} мин")
    } else if rest == 0 {
        format!("{hours} ч")
    } else {
        format!("{hours} ч {rest} мин")
    }
}

/// `23.5 → "23,5"`, `21.0 → "21"` — a Russian decimal comma.
pub fn format_decimal(value: f64) -> String {
    let rounded = (value * 10.0).round_ties_even() / 10.0;
    py_g(rounded).replace('.', ",")
}

/// `"above"` / `"below"` when `value` is outside his norm corridor
/// (`mean` ± `NORM_CORRIDOR_SD` standard deviations), else `None`.
pub fn norm_side(
    value: Option<f64>,
    mean: Option<f64>,
    spread: Option<f64>,
) -> Option<&'static str> {
    let (Some(value), Some(mean), Some(spread)) = (value, mean, spread) else {
        return None;
    };
    if spread <= 0.0 {
        return None;
    }
    let offset = value - mean;
    if offset.abs() <= NORM_CORRIDOR_SD * spread {
        return None;
    }
    Some(if offset > 0.0 { "above" } else { "below" })
}

/// JSON-friendly [`norm_side`] for callers holding context values.
pub fn norm_side_values(
    value: &Value,
    mean: Option<&Value>,
    spread: Option<&Value>,
) -> Option<&'static str> {
    norm_side(
        value_as_f64(value),
        mean.and_then(value_as_f64),
        spread.and_then(value_as_f64),
    )
}

/// ` (выше нормы 85)` / ` (ниже нормы 85)` — or "" when there is no norm yet,
/// or today sits inside his usual corridor around it.
fn vs_baseline(value: &Value, mean: Option<&Value>, spread: Option<&Value>) -> String {
    let Some(side) = norm_side_values(value, mean, spread) else {
        return String::new();
    };
    let word = if side == "above" {
        "выше"
    } else {
        "ниже"
    };
    let mean_text = mean.map(num_text).unwrap_or_default();
    format!(" ({word} нормы {mean_text})")
}

/// `86.0 → "86"`, `86.1 → "86.1"` — no trailing-zero noise in a message.
pub fn num_text(value: &Value) -> String {
    match value {
        Value::Number(n) => n.as_f64().map(py_g).unwrap_or_else(|| n.to_string()),
        Value::Bool(b) => {
            if *b {
                "1".to_string()
            } else {
                "0".to_string()
            }
        }
        Value::String(s) => match s.trim().parse::<f64>() {
            Ok(number) => py_g(number),
            Err(_) => s.clone(),
        },
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
