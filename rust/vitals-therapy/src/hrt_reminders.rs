//! HRT reminders — hormone-panel bloodwork seeding + the two scheduled nags.

use crate::hrt_cycle_service;
use crate::hrt_service;
use crate::util::apply_ui_language;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use vitals_core::alerts_service;
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Severity};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::{db_now, format_date_human, today_local};

pub const LABS_DUE_KEY: &str = "hrt.labs_due";
pub const INJECTION_DUE_KEY: &str = "hrt.injection_due";

/// Hormone / safety panel: canonical marker name -> retest interval (days).
pub const HORMONE_PANEL: &[(&str, i64)] = &[
    ("Тестостерон общий", 90),
    ("Тестостерон свободный", 90),
    ("Эстрадиол", 90),
    ("ЛГ", 90),
    ("ФСГ", 90),
    ("Пролактин", 90),
    ("ГСПГ", 90),
    ("Гематокрит", 90),
    ("Гемоглобин", 90),
    ("АЛТ", 90),
    ("АСТ", 90),
    ("ПСА", 180),
];

const PANEL_CATEGORY: &str = "hrt_panel";

/// How stale the panel may get before nagging, by cycle kind.
pub const PANEL_WINDOW_BY_KIND: &[(&str, i64)] = &[("course", 90), ("pct", 30)];

/// `PANEL_WINDOW_BY_KIND.get(kind, 90)`.
pub fn panel_window(kind: &str) -> i64 {
    PANEL_WINDOW_BY_KIND
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| *v)
        .unwrap_or(90)
}

/// Minimal port of `labs_service.normalize_marker` (the panel names are
/// already canonical, so this only trims/capitalizes like the Python helper).
pub fn normalize_marker(name: &str) -> String {
    let cleaned = name.trim().replace('ё', "е").replace('Ё', "Е");
    if cleaned.is_empty() {
        return cleaned;
    }
    let first_word = cleaned.split_whitespace().next().unwrap_or("");
    if first_word.chars().skip(1).any(|c| c.is_uppercase()) {
        return cleaned;
    }
    let mut chars = cleaned.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => cleaned,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeedPanelResult {
    pub created: i64,
    pub updated: i64,
}

/// Register the panel markers in the Labs catalog. Idempotent — creates a
/// missing marker, and backfills category/retest only when unset.
pub async fn seed_hormone_panel(conn: &mut Conn) -> CoreResult<SeedPanelResult> {
    let mut created = 0i64;
    let mut updated = 0i64;
    let now = db_now();
    for (name, interval) in HORMONE_PANEL {
        let normalized = normalize_marker(name);
        let existing = conn
            .query_one(
                "SELECT * FROM lab_markers WHERE name = ?",
                vitals_core::params![normalized.as_str()],
            )
            .await?;
        if let Some(row) = existing {
            let mut touched = false;
            let category = row.opt_str("category");
            let retest = row.opt_int("retest_interval_days");
            let new_category = if category.is_none() {
                touched = true;
                Some(PANEL_CATEGORY.to_string())
            } else {
                category
            };
            let new_retest = if retest.is_none() {
                touched = true;
                Some(*interval)
            } else {
                retest
            };
            if touched {
                let Some(id) = row.int("id") else {
                    return Err(CoreError::Db("lab_markers.id missing".to_string()));
                };
                conn.execute(
                    "UPDATE lab_markers SET category = ?, retest_interval_days = ?, \
                     updated_at = ? WHERE id = ?",
                    vec![
                        SqlVal::text_opt(new_category),
                        SqlVal::int_opt(new_retest),
                        SqlVal::DateTime(now),
                        SqlVal::Int(id),
                    ],
                )
                .await?;
                updated += 1;
            }
        } else {
            conn.insert(
                "INSERT INTO lab_markers (domain, name, category, tier, \
                 retest_interval_days, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
                vec![
                    SqlVal::from("labs"),
                    SqlVal::from(normalized.as_str()),
                    SqlVal::from(PANEL_CATEGORY),
                    SqlVal::Int(2),
                    SqlVal::Int(*interval),
                    SqlVal::DateTime(now),
                    SqlVal::DateTime(now),
                ],
            )
            .await?;
            created += 1;
        }
    }
    tracing::info!(
        "hrt_reminders.seed_hormone_panel: {} created, {} updated",
        created,
        updated
    );
    Ok(SeedPanelResult { created, updated })
}

/// English marker names recognized alongside the canonical Russian panel
/// names when checking whether hormone bloodwork is overdue.
pub const HORMONE_PANEL_EN_ALIASES: &[&str] = &[
    "Total testosterone",
    "Testosterone",
    "Testosterone total",
    "Free testosterone",
    "Testosterone free",
    "Estradiol",
    "LH",
    "FSH",
    "Prolactin",
    "SHBG",
    "Hematocrit",
    "Hemoglobin",
    "ALT",
    "AST",
    "PSA",
];

fn panel_names() -> Vec<String> {
    let mut names: Vec<String> = HORMONE_PANEL
        .iter()
        .map(|(name, _)| normalize_marker(name))
        .collect();
    for alias in HORMONE_PANEL_EN_ALIASES {
        names.push(alias.to_string());
    }
    names
}

async fn latest_panel_result_date(conn: &mut Conn) -> CoreResult<Option<Date>> {
    let names = panel_names();
    let placeholders = vec!["?"; names.len()].join(", ");
    let params: Vec<SqlVal> = names.iter().map(|n| SqlVal::from(n.as_str())).collect();
    let sql = format!(
        "SELECT date FROM lab_results WHERE marker IN ({placeholders}) \
         ORDER BY date DESC LIMIT 1"
    );
    let row = conn.query_one(&sql, params).await?;
    Ok(row.and_then(|r| r.date("date")))
}

/// Raise/clear the bloodwork-due warn for the active cycle.
pub async fn refresh_labs_due(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<()> {
    let today = on_date.unwrap_or_else(today_local);
    let cycle = hrt_cycle_service::active_cycle(conn, Some(today)).await?;
    let Some(cycle) = cycle else {
        alerts_service::resolve_by_key(conn, LABS_DUE_KEY, "").await?;
        return Ok(());
    };
    let window = panel_window(&cycle.kind);
    let latest = latest_panel_result_date(conn).await?;
    let overdue = latest
        .map(|latest| (today - latest).get_days() as i64 > window)
        .unwrap_or(true);
    if overdue {
        if alerts_service::was_dismissed_today(conn, LABS_DUE_KEY, "", None).await? {
            return Ok(());
        }
        let message = vitals_core::tr!("alert.hrt_labs_due", days = window);
        alerts_service::raise_alert(
            conn,
            Domain::Hrt.as_str(),
            Severity::Warn.as_str(),
            &message,
            LABS_DUE_KEY,
            "",
            false,
        )
        .await?;
    } else {
        alerts_service::resolve_by_key(conn, LABS_DUE_KEY, "").await?;
    }
    Ok(())
}

async fn compound_display_name(conn: &mut Conn, key: &str) -> CoreResult<String> {
    let Some(compound) = hrt_service::get_compound(conn, key).await? else {
        return Ok(key.to_string());
    };
    let name_ru = compound.name_ru.as_deref().unwrap_or("");
    let localized = if vitals_core::i18n::current_lang() == "ru" {
        pick_nonempty(&[name_ru, compound.name.as_str()])
    } else {
        pick_nonempty(&[compound.name.as_str(), name_ru])
    };
    Ok(localized.unwrap_or_else(|| key.to_string()))
}

async fn last_actual_dose_date(conn: &mut Conn, compound_key: &str) -> CoreResult<Option<Date>> {
    let row = conn
        .query_one(
            "SELECT date FROM hrt_doses WHERE compound_key = ? ORDER BY date DESC LIMIT 1",
            vitals_core::params![compound_key],
        )
        .await?;
    Ok(row.and_then(|r| r.date("date")))
}

/// Per active-cycle-item: nag if the last shot the fixed grid expected by today
/// hasn't been logged.
pub async fn refresh_injection_due(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<()> {
    let today = on_date.unwrap_or_else(today_local);
    let cycle = hrt_cycle_service::active_cycle(conn, Some(today)).await?;
    let mut planned_keys: HashSet<String> = HashSet::new();

    if let Some(cycle) = cycle {
        for item in &cycle.items {
            let entity = item.compound_key.clone();
            planned_keys.insert(entity.clone());
            let planned = hrt_cycle_service::expand_item_schedule(
                item,
                cycle.start_date,
                cycle.start_date,
                today,
            );
            if planned.is_empty() {
                alerts_service::resolve_by_key(conn, INJECTION_DUE_KEY, &entity).await?;
                continue;
            }
            let last_planned = planned[planned.len() - 1].0;
            let last_actual = last_actual_dose_date(conn, &entity).await?;
            let overdue = match last_actual {
                None => true,
                Some(actual) => actual < last_planned,
            };
            if overdue {
                if alerts_service::was_dismissed_today(conn, INJECTION_DUE_KEY, &entity, None)
                    .await?
                {
                    continue;
                }
                let compound = compound_display_name(conn, &entity).await?;
                let date = format_date_human(last_planned, None);
                let message =
                    vitals_core::tr!("alert.hrt_injection_due", compound = compound, date = date);
                alerts_service::raise_alert(
                    conn,
                    Domain::Hrt.as_str(),
                    Severity::Info.as_str(),
                    &message,
                    INJECTION_DUE_KEY,
                    &entity,
                    false,
                )
                .await?;
            } else {
                alerts_service::resolve_by_key(conn, INJECTION_DUE_KEY, &entity).await?;
            }
        }
    }

    // Clear stale nags for compounds no longer in the active plan.
    let active_alerts = alerts_service::list_active(conn, Some(Domain::Hrt.as_str())).await?;
    for alert in &active_alerts {
        if alert.str("alert_key").as_deref() != Some(INJECTION_DUE_KEY) {
            continue;
        }
        let entity = alert.opt_str("entity_ref").unwrap_or_default();
        if !planned_keys.contains(&entity) {
            alerts_service::resolve_by_key(conn, INJECTION_DUE_KEY, &entity).await?;
        }
    }
    Ok(())
}

/// Run both reminders — called from the dashboard load and the scheduled job.
pub async fn refresh_all(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<()> {
    refresh_labs_due(conn, on_date).await?;
    refresh_injection_due(conn, on_date).await?;
    Ok(())
}

/// Daily HRT reminders job body (the scheduler owns the transaction).
pub async fn reminders_job(conn: &mut Conn) -> CoreResult<()> {
    let lang = apply_ui_language(conn).await;
    vitals_core::i18n::with_lang(lang, refresh_all(conn, None)).await
}

/// Convenience job entry point that owns the connection/transaction.
pub async fn reminders_job_db(db: &vitals_core::db::Db) -> CoreResult<()> {
    let mut conn = db.acquire().await?;
    conn.begin().await?;
    let result = reminders_job(&mut conn).await;
    match result {
        Ok(()) => {
            conn.commit().await?;
            Ok(())
        }
        Err(err) => {
            let _ = conn.rollback().await;
            Err(err)
        }
    }
}

fn pick_nonempty(values: &[&str]) -> Option<String> {
    values
        .iter()
        .find(|s| !s.is_empty())
        .map(|s| (*s).to_string())
}
