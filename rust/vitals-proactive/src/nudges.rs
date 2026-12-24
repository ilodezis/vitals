//! Nudges as data: specs + one engine that checks cooldowns and hands text to
//! delivery (quiet hours and the daily budget live there).
//!
//! Ported from `vitals/services/proactive/nudges.py`.

use std::collections::HashMap;

use jiff::civil::{Date, DateTime};
use jiff::{SignedDuration, ToSpan};
use serde_json::{json, Map, Value};

use vitals_core::db::{Conn, Db, DbRowHelpers};
use vitals_core::errors::CoreResult;
use vitals_core::i18n;
use vitals_core::params;
use vitals_core::timeutils::now_local;
use vitals_fitness::nutrition_service;
use vitals_garmin::garmin_service;
use vitals_notify::channels::{build_notifier, Notifier};
use vitals_notify::delivery::{self, Notification, SendRequest, CATEGORY_NUDGE};
use vitals_runtime::RedisHandle;
use vitals_settings::prefs;

use crate::llm::load_config;
use crate::util::{py_g, truthy};

pub const CATEGORY_ACTIVITY: &str = prefs::CATEGORY_ACTIVITY;
pub const CATEGORY_NUTRITION: &str = prefs::CATEGORY_NUTRITION;
pub const CATEGORY_DATA: &str = prefs::CATEGORY_DATA;

pub const STEPS_TARGET: i64 = 8000;
pub const PROTEIN_MIN_GAP_G: f64 = 25.0;
pub const GARMIN_SILENT_DAYS: i64 = 2;
pub const GARMIN_SILENT_KEY: &str = "garmin_silent";

#[derive(Debug, Clone, Copy)]
pub struct NudgeSpec {
    pub key: &'static str,
    pub category: &'static str,
    pub cooldown_h: i64,
}

pub const NUDGES: &[NudgeSpec] = &[
    NudgeSpec {
        key: "steps_short",
        category: CATEGORY_ACTIVITY,
        cooldown_h: 24,
    },
    NudgeSpec {
        key: "protein_short",
        category: CATEGORY_NUTRITION,
        cooldown_h: 24,
    },
    NudgeSpec {
        key: GARMIN_SILENT_KEY,
        category: CATEGORY_DATA,
        cooldown_h: 24,
    },
];

struct NudgeContext {
    now: DateTime,
    today: Date,
    values: Map<String, Value>,
}

impl NudgeContext {
    fn new(now: DateTime, today: Date) -> Self {
        Self {
            now,
            today,
            values: Map::new(),
        }
    }
}

async fn evaluate(conn: &mut Conn, key: &str, ctx: &mut NudgeContext) -> CoreResult<bool> {
    match key {
        "steps_short" => {
            let hour = ctx.now.hour();
            if !(18..22).contains(&hour) {
                return Ok(false);
            }
            let Some(row) = garmin_service::get_daily(conn, ctx.today).await? else {
                return Ok(false);
            };
            let Some(steps) = row.steps.filter(|s| *s != 0) else {
                return Ok(false);
            };
            ctx.values.insert("steps".into(), json!(steps));
            Ok(steps < STEPS_TARGET)
        }
        "protein_short" => {
            let hour = ctx.now.hour();
            if !(16..21).contains(&hour) {
                return Ok(false);
            }
            let meals = nutrition_service::list_meals_for_date(conn, ctx.today).await?;
            if meals.is_empty() {
                return Ok(false);
            }
            let eaten: f64 = meals.iter().filter_map(|m| m.protein_g).sum();
            if eaten == 0.0 {
                return Ok(false);
            }
            let target = load_config().nutrition_protein_target_g;
            ctx.values.insert("protein_eaten".into(), json!(eaten));
            ctx.values.insert("protein_target".into(), json!(target));
            Ok(target - eaten >= PROTEIN_MIN_GAP_G)
        }
        GARMIN_SILENT_KEY => {
            let Some(row) = garmin_service::latest_daily(conn, Some(ctx.today)).await? else {
                return Ok(false);
            };
            let gap = i64::from((ctx.today - row.date).get_days());
            if gap < GARMIN_SILENT_DAYS {
                return Ok(false);
            }
            let last = last_sent_at(conn, GARMIN_SILENT_KEY).await?;
            if let Some(last) = last {
                if last.date() >= row.date + GARMIN_SILENT_DAYS.days() {
                    return Ok(false);
                }
            }
            ctx.values.insert(
                "garmin_last_date".into(),
                Value::String(row.date.strftime("%Y-%m-%d").to_string()),
            );
            ctx.values.insert("garmin_gap_days".into(), json!(gap));
            Ok(true)
        }
        _ => Err(vitals_core::CoreError::Internal(format!(
            "unknown nudge {key}"
        ))),
    }
}

fn render(key: &str, ctx: &NudgeContext) -> String {
    match key {
        "steps_short" => {
            let steps = ctx.values.get("steps").and_then(Value::as_i64).unwrap_or(0);
            format!("Шагов сегодня {steps} из {STEPS_TARGET}. Вечерняя прогулка закрывает разницу.")
        }
        "protein_short" => {
            let eaten = ctx
                .values
                .get("protein_eaten")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let target = ctx
                .values
                .get("protein_target")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            format!(
                "Белок {} из {} г — ещё {} г, и день закрыт.",
                py_g(eaten),
                py_g(target),
                py_g(target - eaten)
            )
        }
        GARMIN_SILENT_KEY => {
            let last_date = ctx
                .values
                .get("garmin_last_date")
                .and_then(Value::as_str)
                .and_then(|s| Date::strptime("%Y-%m-%d", s).ok());
            let when = last_date
                .map(|d| d.strftime("%d.%m").to_string())
                .unwrap_or_default();
            let gap = ctx
                .values
                .get("garmin_gap_days")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let unit = i18n::plural(gap as f64, "день", "дня", Some("дней"), "ru");
            format!("Garmin молчит с {when} ({gap} {unit}). Часы не синхронизировались.")
        }
        _ => String::new(),
    }
}

pub fn dedupe_key(key: &str, now: DateTime) -> String {
    format!("nudge:{key}:{}", now.strftime("%Y-%m-%dT%H"))
}

pub async fn last_sent_at(conn: &mut Conn, key: &str) -> CoreResult<Option<DateTime>> {
    let pattern = format!("nudge:{key}:%");
    let row = conn
        .query_one(
            "SELECT sent_at FROM notifications WHERE dedupe_key LIKE ? \
             ORDER BY sent_at DESC LIMIT 1",
            params![pattern],
        )
        .await?;
    Ok(row.and_then(|r| r.opt_datetime("sent_at")))
}

async fn last_sent_map(conn: &mut Conn) -> CoreResult<HashMap<String, DateTime>> {
    let rows = conn
        .query_all(
            "SELECT dedupe_key, sent_at FROM notifications WHERE dedupe_key LIKE 'nudge:%' \
             ORDER BY sent_at DESC",
            vec![],
        )
        .await?;
    let mut latest: HashMap<String, DateTime> = HashMap::new();
    for row in rows {
        let Some(dedupe) = row.opt_str("dedupe_key") else {
            continue;
        };
        let Some(rest) = dedupe.strip_prefix("nudge:") else {
            continue;
        };
        let Some((key, _)) = rest.split_once(':') else {
            continue;
        };
        let Some(sent_at) = row.opt_datetime("sent_at") else {
            continue;
        };
        latest
            .entry(key.to_string())
            .and_modify(|cur| {
                if sent_at > *cur {
                    *cur = sent_at;
                }
            })
            .or_insert(sent_at);
    }
    Ok(latest)
}

pub async fn run(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    now: Option<DateTime>,
    today: Option<Date>,
) -> CoreResult<Vec<Notification>> {
    let now = now.unwrap_or_else(now_local);
    let today = today.unwrap_or(now.date());
    let settings = prefs::get_prefs(conn)
        .await
        .unwrap_or_else(|_| prefs::defaults());
    let categories = settings.get("nudges").cloned().unwrap_or(Value::Null);
    let last_sent = last_sent_map(conn).await?;
    let mut ctx = NudgeContext::new(now, today);
    let mut sent: Vec<Notification> = Vec::new();
    for spec in NUDGES {
        let enabled = categories.get(spec.category).map(truthy).unwrap_or(true);
        if !enabled {
            continue;
        }
        if let Some(last) = last_sent.get(spec.key).copied() {
            if now.duration_since(last) < SignedDuration::from_hours(spec.cooldown_h) {
                continue;
            }
        }
        let holds = match evaluate(conn, spec.key, &mut ctx).await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(key = spec.key, error = %err, "nudge failed to evaluate; skipped");
                continue;
            }
        };
        if !holds {
            continue;
        }
        let text = render(spec.key, &ctx);
        let row = delivery::send(
            conn,
            notifier,
            SendRequest::new(text, CATEGORY_NUDGE)
                .dedupe_key(dedupe_key(spec.key, now))
                .now(now),
        )
        .await?;
        if let Some(row) = row {
            sent.push(row);
        }
    }
    Ok(sent)
}

pub async fn nudges_job(db: &Db, redis: Option<&RedisHandle>) -> CoreResult<()> {
    let _ = redis;
    let cfg = load_config();
    let Some(notifier) = build_notifier(Some(&cfg)) else {
        return Ok(());
    };
    let mut conn = db.acquire().await?;
    run(&mut conn, Some(notifier.as_ref()), None, None).await?;
    conn.commit().await
}
