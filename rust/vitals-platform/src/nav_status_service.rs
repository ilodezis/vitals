//! The rail's status card — today's numbers, not today's plumbing.
//!
//! Ported from `vitals/services/nav_status_service.py`. `rail_stats_raw`
//! returns plain values (what the JSON API serves — the client formats them);
//! `rail_stats` phrases those values for the Jinja templates.
//!
//! Like `modules_service.get_enabled_modules` it NEVER raises — the chrome must
//! render even when a domain is unreadable, and a domain that throws simply
//! loses its row.

use std::collections::HashSet;

use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::config::CoreConfig;
use vitals_core::db::Conn;
use vitals_core::i18n::{self, decimal, plural};
use vitals_core::timeutils::today_local;
use vitals_core::CoreResult;
use vitals_fitness::{hevy_service, nutrition_service};
use vitals_garmin::garmin_service;
use vitals_labs::labs_service;
use vitals_runtime::RedisHandle;
use vitals_settings::modules_service::{self, EnabledModules};
use vitals_therapy::{glp1_service, hrt_cycle_service, hrt_service};
use vitals_weight::weight_service;

use crate::util;

/// Days a source may go quiet before its row reports the silence instead of a
/// number. Garmin syncs nightly; a training week with three rest days is normal.
pub const QUIET_AFTER_RECOVERY: i64 = 2;
pub const QUIET_AFTER_WORKOUTS: i64 = 5;

/// One row of the card as plain values. Only the fields of the row's own `key`
/// are set; `days_since` also stands in for the number when a source has gone
/// quiet (`recovery`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RailStat {
    pub key: String,  // weight | recovery | nutrition | workouts
    pub tone: String, // '' | 'good' | 'bad' | 'warn'
    pub weight_kg: Option<f64>,
    pub delta_kg: Option<f64>,
    pub sleep_seconds: Option<i64>,
    pub readiness: Option<i64>,
    pub calories: Option<f64>,
    pub calories_max: Option<f64>,
    pub protein_g: Option<f64>,
    pub days_since: Option<i64>,
}

impl RailStat {
    fn new(key: &str) -> Self {
        Self {
            key: key.to_string(),
            ..Self::default()
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key,
            "tone": self.tone,
            "weight_kg": self.weight_kg,
            "delta_kg": self.delta_kg,
            "sleep_seconds": self.sleep_seconds,
            "readiness": self.readiness,
            "calories": self.calories,
            "calories_max": self.calories_max,
            "protein_g": self.protein_g,
            "days_since": self.days_since,
        })
    }
}

/// The row as the templates show it: the numbers already turned into words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatRow {
    pub key: String,
    pub value: String,
    pub sub: String,
    pub tone: String,
}

impl StatRow {
    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key,
            "value": self.value,
            "sub": self.sub,
            "tone": self.tone,
        })
    }
}

/// "today" / "yesterday" / "N days ago".
pub fn ago(days: i64) -> String {
    if days <= 0 {
        return i18n::t("sync.today", &[]);
    }
    if days == 1 {
        return i18n::t("sync.yesterday", &[]);
    }
    let lang = i18n::current_lang();
    let word = plural(
        days as f64,
        &i18n::t("sync.day_one", &[]),
        &i18n::t("sync.day_few", &[]),
        Some(&i18n::t("sync.day_many", &[])),
        &lang,
    );
    i18n::t("sync.days_ago", &[("n", days.to_string()), ("word", word)])
}

fn is_enabled(em: &EnabledModules, key: &str) -> bool {
    em.get(key)
        .copied()
        .unwrap_or_else(|| modules_service::CORE_KEYS.contains(&key))
}

async fn weight_stat(conn: &mut Conn) -> CoreResult<Option<RailStat>> {
    let logs = weight_service::list_active_weights(conn, None, None).await?;
    let Some(latest) = logs.last() else {
        return Ok(None);
    };
    let delta = weight_service::weekly_trend_delta(conn, Some(&logs), None).await?;
    let tone = match delta {
        Some(d) if d < 0.0 => "good",
        Some(d) if d > 0.0 => "bad",
        _ => "",
    };
    Ok(Some(RailStat {
        key: "weight".to_string(),
        tone: tone.to_string(),
        weight_kg: Some(latest.weight_kg),
        delta_kg: delta,
        ..RailStat::default()
    }))
}

async fn recovery_stat(conn: &mut Conn) -> CoreResult<Option<RailStat>> {
    let Some(row) = garmin_service::latest_daily(conn, None).await? else {
        return Ok(None);
    };
    let gap = i64::from((today_local() - row.date).get_days());
    if gap > QUIET_AFTER_RECOVERY {
        let mut stat = RailStat::new("recovery");
        stat.tone = "warn".to_string();
        stat.days_since = Some(gap);
        return Ok(Some(stat));
    }
    if !row.sleep_seconds.is_some_and(|s| s > 0) {
        return Ok(None);
    }
    Ok(Some(RailStat {
        key: "recovery".to_string(),
        sleep_seconds: row.sleep_seconds,
        readiness: row.training_readiness,
        ..RailStat::default()
    }))
}

async fn nutrition_stat(conn: &mut Conn, cfg: &CoreConfig) -> CoreResult<Option<RailStat>> {
    let summary = nutrition_service::daily_summary(conn, today_local(), cfg).await?;
    let meal_count = summary
        .get("meal_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if meal_count == 0 {
        return Ok(None);
    }
    let totals = summary.get("totals").cloned().unwrap_or(Value::Null);
    let goals = summary.get("goals").cloned().unwrap_or(Value::Null);
    let calories = util::as_f64(totals.get("calories")).unwrap_or(0.0);
    let protein = util::as_f64(totals.get("protein_g")).unwrap_or(0.0);
    let ceiling = util::as_f64(goals.get("calories_max")).filter(|v| *v != 0.0);
    let over = ceiling.is_some_and(|c| util::py_round_int(calories) as f64 > c);
    Ok(Some(RailStat {
        key: "nutrition".to_string(),
        tone: if over {
            "bad".to_string()
        } else {
            String::new()
        },
        calories: Some(calories),
        calories_max: ceiling,
        protein_g: Some(protein),
        ..RailStat::default()
    }))
}

async fn workouts_stat(conn: &mut Conn) -> CoreResult<Option<RailStat>> {
    let Some(last) = hevy_service::latest_workout_date(conn).await? else {
        return Ok(None);
    };
    let gap = i64::from((today_local() - last).get_days());
    Ok(Some(RailStat {
        key: "workouts".to_string(),
        tone: if gap > QUIET_AFTER_WORKOUTS {
            "warn".to_string()
        } else {
            String::new()
        },
        days_since: Some(gap),
        ..RailStat::default()
    }))
}

/// Today's readout for every enabled domain as plain values, in display order.
/// Never raises.
pub async fn rail_stats_raw(conn: &mut Conn, enabled: Option<&EnabledModules>) -> Vec<RailStat> {
    let cfg = CoreConfig::load().unwrap_or_else(|_| CoreConfig::defaults());
    rail_stats_raw_with_config(conn, enabled, &cfg).await
}

/// Same as [`rail_stats_raw`], reusing a caller-supplied config.
pub async fn rail_stats_raw_with_config(
    conn: &mut Conn,
    enabled: Option<&EnabledModules>,
    cfg: &CoreConfig,
) -> Vec<RailStat> {
    let mut rows = Vec::new();
    if enabled.map(|em| is_enabled(em, "weight")).unwrap_or(true) {
        match weight_stat(conn).await {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err(e) => tracing::warn!("nav status: weight row failed: {e}"),
        }
    }
    if enabled.map(|em| is_enabled(em, "garmin")).unwrap_or(true) {
        match recovery_stat(conn).await {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err(e) => tracing::warn!("nav status: garmin row failed: {e}"),
        }
    }
    if enabled
        .map(|em| is_enabled(em, "nutrition"))
        .unwrap_or(true)
    {
        match nutrition_stat(conn, cfg).await {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err(e) => tracing::warn!("nav status: nutrition row failed: {e}"),
        }
    }
    if enabled.map(|em| is_enabled(em, "hevy")).unwrap_or(true) {
        match workouts_stat(conn).await {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err(e) => tracing::warn!("nav status: hevy row failed: {e}"),
        }
    }
    rows
}

/// The row as the templates show it: the numbers already turned into words.
pub fn phrase(stat: &RailStat) -> StatRow {
    if stat.key == "weight" {
        let mut sub = String::new();
        if let Some(delta) = stat.delta_kg {
            // U+2212 minus, not a hyphen.
            let text = format!("{delta:+.1}").replace('-', "−");
            sub = decimal(&text);
        }
        let value = decimal(&format!("{:.1}", stat.weight_kg.unwrap_or(0.0)));
        return StatRow {
            key: "weight".to_string(),
            value: format!("{value} {}", i18n::t("common.kg", &[])),
            sub,
            tone: stat.tone.clone(),
        };
    }
    if stat.key == "recovery" {
        if let Some(days_since) = stat.days_since {
            return StatRow {
                key: "recovery".to_string(),
                value: ago(days_since),
                sub: String::new(),
                tone: stat.tone.clone(),
            };
        }
        let seconds = stat.sleep_seconds.unwrap_or(0);
        let hours = seconds / 60 / 60;
        let minutes = (seconds / 60) % 60;
        let sub = match stat.readiness {
            Some(readiness) => i18n::t("stat.readiness", &[("n", readiness.to_string())]),
            None => String::new(),
        };
        return StatRow {
            key: "recovery".to_string(),
            value: format!("{hours}:{minutes:02}"),
            sub,
            tone: String::new(),
        };
    }
    if stat.key == "nutrition" {
        let ceiling = stat
            .calories_max
            .map(|c| format!(" / {}", util::py_round_int(c)))
            .unwrap_or_default();
        let value = format!(
            "{}{} {}",
            util::py_round_int(stat.calories.unwrap_or(0.0)),
            ceiling,
            i18n::t("common.kcal", &[])
        );
        let sub = i18n::t(
            "stat.protein",
            &[
                (
                    "n",
                    util::py_round_int(stat.protein_g.unwrap_or(0.0)).to_string(),
                ),
                ("unit", i18n::t("common.g", &[])),
            ],
        );
        return StatRow {
            key: "nutrition".to_string(),
            value,
            sub,
            tone: stat.tone.clone(),
        };
    }
    StatRow {
        key: stat.key.clone(),
        value: ago(stat.days_since.unwrap_or(0)),
        sub: String::new(),
        tone: stat.tone.clone(),
    }
}

/// Today's readout for every enabled domain, in display order. Never raises.
pub async fn rail_stats(conn: &mut Conn, enabled: Option<&EnabledModules>) -> Vec<StatRow> {
    rail_stats_raw(conn, enabled)
        .await
        .iter()
        .map(phrase)
        .collect()
}

/// The enabled-module set used by the More screen's summary.
pub fn enabled_keys(enabled: Option<&EnabledModules>) -> HashSet<String> {
    let Some(enabled) = enabled else {
        return modules_service::MODULE_REGISTRY
            .iter()
            .map(|s| s.key.to_string())
            .collect();
    };
    let mut on: HashSet<String> = enabled
        .iter()
        .filter(|(_, v)| **v)
        .map(|(k, _)| k.clone())
        .collect();
    for key in modules_service::CORE_KEYS {
        if enabled.get(*key).copied().unwrap_or(true) {
            on.insert((*key).to_string());
        }
    }
    on
}

/// Raw per-module stats for the More screen (only enabled modules included).
pub async fn more_stats_raw(
    conn: &mut Conn,
    enabled: Option<&EnabledModules>,
) -> CoreResult<Value> {
    let cfg = CoreConfig::load().unwrap_or_else(|_| CoreConfig::defaults());
    more_stats_raw_with_deps(conn, enabled, &cfg, None).await
}

/// Same as [`more_stats_raw`], reusing a caller-supplied config and Redis cache.
pub async fn more_stats_raw_with_deps(
    conn: &mut Conn,
    enabled: Option<&EnabledModules>,
    cfg: &CoreConfig,
    redis: Option<&RedisHandle>,
) -> CoreResult<Value> {
    let on = enabled_keys(enabled);
    let today = today_local();
    let mut out = serde_json::Map::new();

    if on.contains("weight") {
        let logs = weight_service::list_active_weights(conn, None, None).await?;
        out.insert(
            "weight".to_string(),
            json!({"weight_kg": logs.last().map(|l| util::round_to(l.weight_kg, 1))}),
        );
    }

    if on.contains("garmin") {
        let daily = garmin_service::latest_daily(conn, None).await?;
        out.insert(
            "garmin".to_string(),
            json!({
                "sleep_score": daily.as_ref().and_then(|d| d.sleep_score),
                "sleep_seconds": daily.as_ref().and_then(|d| d.sleep_seconds),
                "hrv": daily
                    .as_ref()
                    .and_then(|d| d.hrv_avg)
                    .map(util::py_round_int),
            }),
        );
    }

    if on.contains("hevy") {
        let last = hevy_service::latest_workout_date(conn).await?;
        out.insert(
            "hevy".to_string(),
            json!({"days_since": last.map(|d| i64::from((today - d).get_days()).max(0))}),
        );
    }

    if on.contains("nutrition") {
        let summary = nutrition_service::daily_summary(conn, today, cfg).await?;
        let has_meals = summary
            .get("meal_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0;
        let calories = if has_meals {
            summary
                .get("totals")
                .and_then(|t| t.get("calories"))
                .and_then(Value::as_f64)
                .map(util::py_round_int)
        } else {
            None
        };
        out.insert("nutrition".to_string(), json!({"calories": calories}));
    }

    if on.contains("glp1") {
        let phase = glp1_service::active_dose_phase(conn, Some(today)).await?;
        let last_inj = glp1_service::last_injection(conn).await?;
        let days_to_next = last_inj
            .as_ref()
            .map(|i| i64::from(((i.date + 7.days()) - today).get_days()));
        let drug = phase
            .as_ref()
            .map(|p| p.drug.clone())
            .or_else(|| last_inj.as_ref().map(|i| i.drug.clone()));
        let dose = phase
            .as_ref()
            .map(|p| p.dose_mg)
            .or_else(|| last_inj.as_ref().map(|i| i.dose_mg));
        out.insert(
            "glp1".to_string(),
            json!({"drug": drug, "dose_mg": dose, "days_to_next": days_to_next}),
        );
    }

    if on.contains("hrt") {
        let cycle = hrt_cycle_service::active_cycle(conn, Some(today)).await?;
        let progress = hrt_service::cycle_progress_data(cycle.as_ref(), today);
        out.insert(
            "hrt".to_string(),
            json!({
                "week": progress.as_ref().map(|p| p.week),
                "weeks": progress.as_ref().and_then(|p| p.weeks),
            }),
        );
    }

    if on.contains("labs") {
        let latest_labs = labs_service::latest_per_marker(conn).await?;
        let out_of_range = if latest_labs.is_empty() {
            0
        } else {
            let latest_lab_date = latest_labs.iter().map(|r| r.date).max();
            latest_labs
                .iter()
                .filter(|r| Some(r.date) == latest_lab_date)
                .filter(|r| labs_service::is_out_of_range(r.flag.as_deref()))
                .count()
        };
        out.insert("labs".to_string(), json!({"out_of_range": out_of_range}));
    }

    if on.contains("supplements") {
        let active = vitals_care::supplements_service::list_supplements(conn, true).await?;
        out.insert(
            "supplements".to_string(),
            json!({"active": active.len(), "active_count": active.len()}),
        );
    }

    if on.contains("interactions") {
        let firing = crate::conflict_service::get_firing_rule_ids(conn).await?;
        out.insert("interactions".to_string(), json!({"firing": firing.len()}));
    }

    if on.contains("charts") {
        let charts = crate::custom_charts_service::list_charts(conn, redis).await;
        out.insert("charts".to_string(), json!({"count": charts.len()}));
    }

    for module in ["genetics", "skincare", "signals", "timeline", "reports"] {
        if on.contains(module) {
            out.insert(module.to_string(), json!({}));
        }
    }

    out.insert("share".to_string(), json!({}));
    let enabled_count = modules_service::MODULE_REGISTRY
        .iter()
        .filter(|s| on.contains(s.key))
        .count();
    out.insert(
        "settings".to_string(),
        json!({
            "enabled": enabled_count,
            "total": modules_service::MODULE_REGISTRY.len(),
        }),
    );

    Ok(Value::Object(out))
}
