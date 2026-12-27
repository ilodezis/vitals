//! Conflict-engine domain-resolver registrations, ported from
//! `vitals/services/conflict_registrations.py` and the SQL queries of the
//! domain services (`resolve_*` functions). Kept in core so `vitals-core`
//! does not depend on domain crates.

use crate::conflict_engine::{register_domain_resolver, DomainResolver};
use crate::db::{Conn, DbRow, DbRowHelpers};
use crate::errors::CoreResult;
use crate::timeutils::{day_of, now_local, parse_time, today_local};
use async_trait::async_trait;
use jiff::civil::{Date, DateTime, Time};
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

// ── Supplements ──────────────────────────────────────────────────────────────

const SLOT_KEYWORDS: &[(&str, &[&str])] = &[
    (
        "MEAL",
        &[
            "с едой",
            "с пищей",
            "во время еды",
            "after food",
            "with food",
            "with meal",
            "with meals",
        ],
    ),
    (
        "PM",
        &["вечер", "ночь", "перед сном", "evening", "night", "bedtime"],
    ),
    ("AM", &["утро", "morning"]),
    (
        "DAY",
        &[
            "день",
            "днем",
            "днём",
            "полдень",
            "day",
            "afternoon",
            "midday",
        ],
    ),
];

/// Coarse AM/PM/MEAL/DAY timing slot from a free-text `timing` value.
pub fn parse_slot(timing: Option<&str>) -> Option<&'static str> {
    let timing = timing?;
    if timing.trim().is_empty() {
        return None;
    }
    let text = timing.trim().to_lowercase().replace('ё', "е");
    for (slot, keywords) in SLOT_KEYWORDS {
        if keywords.iter().any(|kw| text.contains(kw)) {
            return Some(slot);
        }
    }
    None
}

pub struct SupplementsResolver;

#[async_trait]
impl DomainResolver for SupplementsResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let rows = conn.query_all("SELECT * FROM supplements", vec![]).await?;
        Ok(rows
            .iter()
            .map(|row| {
                let key = row.str("key").unwrap_or_default();
                json!({
                    "id": row.int("id"),
                    "ref": format!("supplement:{key}"),
                    "key": key,
                    "active": row.boolean("active").unwrap_or(false),
                    "name": row.str("name"),
                    "timing_slot": parse_slot(row.opt_str("timing").as_deref()),
                })
            })
            .collect())
    }
}

// ── Genetics ─────────────────────────────────────────────────────────────────

pub struct GeneticsResolver;

#[async_trait]
impl DomainResolver for GeneticsResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let rows = conn
            .query_all("SELECT * FROM genetic_variants", vec![])
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let marker = row.opt_str("marker")?;
                if marker.is_empty() {
                    return None;
                }
                Some(json!({
                    "marker": marker,
                    "gene": row.opt_str("gene"),
                    "genotype": row.opt_str("genotype"),
                }))
            })
            .collect())
    }
}

// ── Skincare ─────────────────────────────────────────────────────────────────

pub const SKINCARE_FLAGS: &[&str] = &[
    "retinoid",
    "azelaic",
    "peel",
    "niacinamide_spf",
    "moisturizer",
    "vitamin_c",
    "benzoyl_peroxide",
];

pub const DEFAULT_DAY_END_HOUR: i8 = 5;
pub const DAY_END_MAX_HOUR: i8 = 6;

/// Format a `day_end` boundary as `HH:MM`.
pub fn format_day_end(time: Time) -> String {
    format!("{:02}:{:02}", time.hour(), time.minute())
}

/// Configured end-of-day boundary from `app_settings` (`proactive.day_end`).
/// Defaults to `05:00` and clamps at `06:00`.
pub async fn owner_day_end(conn: &mut Conn) -> CoreResult<Time> {
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            crate::params!["proactive"],
        )
        .await?;
    let mut day_end = Time::constant(DEFAULT_DAY_END_HOUR, 0, 0, 0);
    let max = Time::constant(DAY_END_MAX_HOUR, 0, 0, 0);
    if let Some(value) = row.and_then(|r| r.json("value")) {
        if let Some(raw) = value.get("day_end").and_then(Value::as_str) {
            if let Some(parsed) = parse_time(raw) {
                day_end = parsed.min(max);
            }
        }
    }
    Ok(day_end)
}

/// Owner day at a specific local wall-clock moment: yesterday until `day_end`
/// has passed.
pub async fn owner_day_at(conn: &mut Conn, moment: DateTime) -> CoreResult<Date> {
    Ok(day_of(moment, owner_day_end(conn).await?))
}

/// The owner's current day: yesterday until `day_end` (05:00 default, clamped
/// at 06:00) has passed.
pub async fn owner_today(conn: &mut Conn) -> CoreResult<Date> {
    owner_day_at(conn, now_local()).await
}

/// Compatibility alias for skincare callers using the unified owner day.
pub async fn skincare_routine_today(conn: &mut Conn) -> CoreResult<Date> {
    owner_today(conn).await
}

pub struct SkincareResolver;

#[async_trait]
impl DomainResolver for SkincareResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let on_date = skincare_routine_today(conn).await?;
        let row = conn
            .query_one(
                "SELECT * FROM skincare_logs WHERE date = ?",
                crate::params![on_date],
            )
            .await?;
        let Some(row) = row else {
            return Ok(vec![]);
        };
        let mut item = Map::new();
        for flag in SKINCARE_FLAGS {
            item.insert(
                (*flag).to_string(),
                Value::Bool(row.boolean(flag).unwrap_or(false)),
            );
        }
        Ok(vec![Value::Object(item)])
    }
}

// ── GLP-1 ────────────────────────────────────────────────────────────────────

pub struct Glp1Resolver;

#[async_trait]
impl DomainResolver for Glp1Resolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let rows = conn
            .query_all(
                "SELECT * FROM glp1_dose_phases WHERE domain = ? ORDER BY start_date",
                crate::params!["glp1"],
            )
            .await?;
        let today = today_local();
        let mut best: Option<DbRow> = None;
        for row in rows {
            let Some(start) = row.date("start_date") else {
                continue;
            };
            let end = row.date("end_date");
            if start <= today && end.map(|e| today <= e).unwrap_or(true) {
                let replace = match &best {
                    None => true,
                    Some(current) => current
                        .date("start_date")
                        .map(|s| start >= s)
                        .unwrap_or(true),
                };
                if replace {
                    best = Some(row);
                }
            }
        }
        let Some(phase) = best else {
            return Ok(vec![]);
        };
        Ok(vec![json!({
            "drug": phase.str("drug"),
            "dose_mg": phase.float("dose_mg"),
            "active": true,
        })])
    }
}

// ── Labs ─────────────────────────────────────────────────────────────────────

fn unit_class(unit: Option<&str>) -> Option<String> {
    let unit = unit?;
    let folded = unit
        .trim()
        .to_lowercase()
        .replace('ё', "е")
        .replace(' ', "");
    if folded.is_empty() {
        return None;
    }
    let folded = folded
        .replace('*', "^")
        .replace('×', "")
        .replace("х10", "10")
        .replace("x10", "10");
    let canonical = match folded.as_str() {
        "%" => "%",
        "10^9/л" | "10^9/l" | "тыс/мкл" | "10^3/мкл" => "10^9/l",
        "10^12/л" | "10^12/l" | "млн/мкл" | "10^6/мкл" => "10^12/l",
        "кл/мкл" | "клеток/мкл" | "количество/мкл" | "ед/мкл" | "/мкл" => {
            "/мкл"
        }
        "ммоль/л" | "mmol/l" | "мэкв/л" | "meq/l" => "mmol/l",
        "нмоль/л" | "nmol/l" => "nmol/l",
        "пмоль/л" | "pmol/l" => "pmol/l",
        "мг/дл" | "mg/dl" => "mg/dl",
        "мкг/дл" | "ug/dl" | "µg/dl" => "ug/dl",
        "пг/мл" | "pg/ml" => "pg/ml",
        "мкмоль/л" | "umol/l" => "umol/l",
        "г/л" | "g/l" => "g/l",
        "г/дл" | "g/dl" => "g/dl",
        "мме/л" | "мкме/мл" | "мкед/мл" | "мед/л" | "miu/l" | "uiu/ml" => {
            "miu/l"
        }
        "ед/л" | "u/l" | "ме/л" => "u/l",
        "нг/мл" | "ng/ml" | "мкг/л" => "ng/ml",
        "фл" | "fl" => "fl",
        "пг" | "pg" => "pg",
        "мм/ч" | "мм/час" | "mm/h" | "mm/hr" => "mm/h",
        _ => return Some(folded),
    };
    Some(canonical.to_string())
}

fn units_compatible(a: Option<&str>, b: Option<&str>) -> bool {
    let ca = unit_class(a);
    let cb = unit_class(b);
    ca.is_none() || cb.is_none() || ca == cb
}

fn rule_scale(marker: &str) -> Option<(&'static str, &'static [(&'static str, f64)])> {
    match marker {
        "Кортизол" => Some(("nmol/l", &[("ug/dl", 27.59)])),
        "Глюкоза" => Some(("mmol/l", &[("mg/dl", 0.0555)])),
        "Креатинин" => Some(("umol/l", &[("mg/dl", 88.4)])),
        "Гемоглобин" => Some(("g/l", &[("g/dl", 10.0)])),
        "25-ОН витамин D" => Some(("ng/ml", &[("nmol/l", 0.4006)])),
        "Витамин B12" => Some(("pg/ml", &[("pmol/l", 1.355)])),
        "Холестерин-ЛПНП" => Some(("mmol/l", &[("mg/dl", 0.02586)])),
        "Кальций общий" => Some(("mmol/l", &[("mg/dl", 0.2495)])),
        "Магний" => Some(("mmol/l", &[("mg/dl", 0.4114)])),
        _ => None,
    }
}

/// A lab value converted to the unit conflict rules write thresholds in, or
/// `None` when its unit is known but cannot be converted.
pub fn labs_rule_value(marker: &str, value: f64, unit: Option<&str>) -> Option<f64> {
    let scale = rule_scale(marker);
    let cls = unit_class(unit);
    let (Some((canonical, factors)), Some(cls)) = (scale, cls) else {
        return Some(value);
    };
    if cls == canonical {
        return Some(value);
    }
    factors
        .iter()
        .find(|(k, _)| *k == cls)
        .map(|(_, factor)| crate::analytics::round_to(value * factor, 4))
}

fn plausible_bounds(marker: &str, cls: &str) -> Option<(f64, f64)> {
    match (marker, cls) {
        ("Эритроциты", "10^12/l") => Some((0.5, 10.0)),
        ("Гемоглобин", "g/l") => Some((20.0, 260.0)),
        ("Гемоглобин", "g/dl") => Some((2.0, 26.0)),
        ("Гематокрит", "%") => Some((5.0, 80.0)),
        ("Лейкоциты", "10^9/l") => Some((0.05, 1000.0)),
        ("Тромбоциты", "10^9/l") => Some((1.0, 5000.0)),
        ("Средний объем эритроцитов", "fl") => Some((40.0, 160.0)),
        ("Среднее содержание гемоглобина в эритроците", "pg") => {
            Some((10.0, 60.0))
        }
        ("Средняя концентрация гемоглобина в эритроците", "g/l") => {
            Some((150.0, 500.0))
        }
        ("Средняя концентрация гемоглобина в эритроците", "g/dl") => {
            Some((15.0, 50.0))
        }
        ("Нейтрофилы", "10^9/l") => Some((0.0, 200.0)),
        ("Лимфоциты", "10^9/l") => Some((0.0, 500.0)),
        ("Моноциты", "10^9/l") => Some((0.0, 50.0)),
        ("Эозинофилы", "10^9/l") => Some((0.0, 50.0)),
        ("Базофилы", "10^9/l") => Some((0.0, 20.0)),
        ("Калий", "mmol/l") => Some((1.0, 12.0)),
        ("Натрий", "mmol/l") => Some((90.0, 200.0)),
        ("Кальций общий", "mmol/l") => Some((0.8, 5.0)),
        ("Гликированный гемоглобин (HbA1c)", "%") => Some((2.0, 25.0)),
        _ => None,
    }
}

fn is_implausible(marker: &str, value: f64, unit: Option<&str>) -> bool {
    let cls = unit_class(unit);
    if cls.as_deref() == Some("%") && !(0.0..=100.0).contains(&value) {
        return true;
    }
    if let Some(cls) = cls.as_deref() {
        if let Some((low, high)) = plausible_bounds(marker, cls) {
            return !(low..=high).contains(&value);
        }
    }
    false
}

fn compute_flag(value: f64, ref_low: Option<f64>, ref_high: Option<f64>) -> Option<&'static str> {
    if ref_low.is_none() && ref_high.is_none() {
        return None;
    }
    let width = match (ref_low, ref_high) {
        (Some(low), Some(high)) => Some(high - low),
        _ => None,
    };
    if let Some(low) = ref_low {
        if value < low {
            let critical = match width {
                Some(width) => value < low - 0.5 * width,
                None => value <= low * (1.0 - 0.30),
            };
            return Some(if critical { "critical_low" } else { "low" });
        }
    }
    if let Some(high) = ref_high {
        if value > high {
            let critical = match width {
                Some(width) => value > high + 0.5 * width,
                None => value >= high * (1.0 + 0.30),
            };
            return Some(if critical { "critical_high" } else { "high" });
        }
    }
    Some("normal")
}

fn lab_flag(
    marker: &str,
    value: f64,
    unit: Option<&str>,
    ref_low: Option<f64>,
    ref_high: Option<f64>,
) -> Option<String> {
    if is_implausible(marker, value, unit) {
        return Some("suspect".to_string());
    }
    compute_flag(value, ref_low, ref_high).map(str::to_string)
}

fn effective_range(row: &DbRow, catalog: Option<&DbRow>) -> (Option<f64>, Option<f64>) {
    let ref_low = row.opt_float("ref_low");
    let ref_high = row.opt_float("ref_high");
    if ref_low.is_some() || ref_high.is_some() {
        return (ref_low, ref_high);
    }
    if let Some(catalog) = catalog {
        let row_unit = row.opt_str("unit");
        let cat_unit = catalog.opt_str("unit");
        if units_compatible(cat_unit.as_deref(), row_unit.as_deref()) {
            return (catalog.opt_float("ref_low"), catalog.opt_float("ref_high"));
        }
    }
    (None, None)
}

fn effective_flag(row: &DbRow, catalog: Option<&DbRow>) -> Option<String> {
    let marker = row.str("marker").unwrap_or_default();
    let value = row.float("value")?;
    let unit = row.opt_str("unit");
    let (low, high) = effective_range(row, catalog);
    if low.is_none() && high.is_none() && !is_implausible(&marker, value, unit.as_deref()) {
        return row.opt_str("flag");
    }
    lab_flag(&marker, value, unit.as_deref(), low, high)
}

pub struct LabsResolver;

#[async_trait]
impl DomainResolver for LabsResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let rows = conn
            .query_all(
                "SELECT * FROM lab_results ORDER BY date DESC, id DESC",
                vec![],
            )
            .await?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut latest: Vec<DbRow> = Vec::new();
        for row in rows {
            let marker = row.str("marker").unwrap_or_default();
            if seen.insert(marker) {
                latest.push(row);
            }
        }
        let marker_rows = conn.query_all("SELECT * FROM lab_markers", vec![]).await?;
        let mut catalog: HashMap<String, DbRow> = HashMap::new();
        for marker_row in marker_rows {
            if let Some(name) = marker_row.str("name") {
                catalog.insert(name, marker_row);
            }
        }
        let mut items = Vec::new();
        for row in latest {
            let marker = row.str("marker").unwrap_or_default();
            let cat = catalog.get(&marker);
            let flag = effective_flag(&row, cat);
            if flag.as_deref() == Some("suspect") {
                continue;
            }
            let unit = row.opt_str("unit");
            let value = row
                .float("value")
                .and_then(|v| labs_rule_value(&marker, v, unit.as_deref()));
            items.push(json!({
                "marker": marker,
                "value": value,
                "flag": flag,
            }));
        }
        Ok(items)
    }
}

// ── Nutrition ────────────────────────────────────────────────────────────────

pub struct NutritionResolver;

#[async_trait]
impl DomainResolver for NutritionResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let today = owner_today(conn).await?;
        let meals = conn
            .query_all(
                "SELECT * FROM meal_logs WHERE date = ? \
                 ORDER BY CASE WHEN eaten_at IS NULL THEN 1 ELSE 0 END, eaten_at ASC, id ASC",
                crate::params![today],
            )
            .await?;
        let sum = |field: &str| -> f64 {
            meals
                .iter()
                .map(|row| row.opt_float(field).unwrap_or(0.0))
                .sum()
        };
        Ok(vec![json!({
            "calories": sum("calories"),
            "protein_g": sum("protein_g"),
            "fat_g": sum("fat_g"),
            "carbs_g": sum("carbs_g"),
        })])
    }
}

// ── HRT ──────────────────────────────────────────────────────────────────────

pub const RECENT_WINDOW_DAYS: i64 = 21;

fn add_hrt_compound(
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
    key: Option<String>,
    compound_class: Option<String>,
    route: Option<String>,
    aromatizes: Option<String>,
) {
    let Some(key) = key else {
        return;
    };
    if key.is_empty() || !seen.insert(key.clone()) {
        return;
    }
    out.push(json!({
        "compound_key": key,
        "compound_class": compound_class,
        "route": route,
        "aromatizes": aromatizes,
        "active": true,
    }));
}

pub struct HrtResolver;

#[async_trait]
impl DomainResolver for HrtResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        let today = today_local();
        let cutoff = today
            .checked_sub(RECENT_WINDOW_DAYS.days())
            .unwrap_or(today);
        let mut seen: HashSet<String> = HashSet::new();
        let mut out: Vec<Value> = Vec::new();

        let doses = conn
            .query_all(
                "SELECT d.compound_key AS compound_key, c.compound_class AS compound_class, \
                 c.route AS route, c.aromatizes AS aromatizes \
                 FROM hrt_doses d LEFT JOIN hrt_compounds c ON d.compound_id = c.id \
                 WHERE d.date >= ?",
                crate::params![cutoff],
            )
            .await?;
        for row in doses {
            add_hrt_compound(
                &mut seen,
                &mut out,
                row.opt_str("compound_key"),
                row.opt_str("compound_class"),
                row.opt_str("route"),
                row.opt_str("aromatizes"),
            );
        }

        let cycles = conn
            .query_all(
                "SELECT * FROM hrt_cycles WHERE domain = ? ORDER BY start_date DESC",
                crate::params!["hrt"],
            )
            .await?;
        let active_cycle = cycles.into_iter().find(|cycle| {
            let Some(start) = cycle.date("start_date") else {
                return false;
            };
            let end = cycle.date("end_date");
            start <= today && end.map(|e| today <= e).unwrap_or(true)
        });
        if let Some(cycle) = active_cycle {
            if let Some(cycle_id) = cycle.int("id") {
                let items = conn
                    .query_all(
                        "SELECT i.compound_key AS compound_key, c.compound_class AS compound_class, \
                         c.route AS route, c.aromatizes AS aromatizes \
                         FROM hrt_cycle_items i \
                         LEFT JOIN hrt_compounds c ON i.compound_id = c.id \
                         WHERE i.cycle_id = ?",
                        crate::params![cycle_id],
                    )
                    .await?;
                for item in items {
                    add_hrt_compound(
                        &mut seen,
                        &mut out,
                        item.opt_str("compound_key"),
                        item.opt_str("compound_class"),
                        item.opt_str("route"),
                        item.opt_str("aromatizes"),
                    );
                }
            }
        }
        Ok(out)
    }
}

// ── Registration ─────────────────────────────────────────────────────────────

/// Register every domain's conflict resolver. Idempotent (re-registering a
/// domain replaces it), so safe to call once per startup.
pub fn register_all_resolvers() {
    register_domain_resolver("supplements", Arc::new(SupplementsResolver));
    register_domain_resolver("genetics", Arc::new(GeneticsResolver));
    register_domain_resolver("skincare", Arc::new(SkincareResolver));
    register_domain_resolver("glp1", Arc::new(Glp1Resolver));
    register_domain_resolver("labs", Arc::new(LabsResolver));
    register_domain_resolver("nutrition", Arc::new(NutritionResolver));
    register_domain_resolver("hrt", Arc::new(HrtResolver));
}

#[cfg(test)]
mod owner_day_tests {
    use super::*;
    use crate::db::{Db, SqlVal};

    async fn setup_db() -> Conn {
        let db = Db::connect_memory().await.unwrap();
        let mut conn = db.acquire().await.unwrap();
        conn.execute(
            "CREATE TABLE app_settings (key TEXT PRIMARY KEY, value TEXT)",
            vec![],
        )
        .await
        .unwrap();
        conn
    }

    async fn set_day_end(conn: &mut Conn, raw: Value) {
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            vec!["proactive".into(), SqlVal::Json(raw)],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn owner_day_at_respects_default_boundary() {
        let mut conn = setup_db().await;
        let d1 = jiff::civil::date(2026, 6, 10);
        let d2 = jiff::civil::date(2026, 6, 11);

        assert_eq!(
            owner_day_at(&mut conn, d1.at(23, 59, 0, 0)).await.unwrap(),
            d1
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(0, 1, 0, 0)).await.unwrap(),
            d1
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(4, 59, 0, 0)).await.unwrap(),
            d1
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(5, 0, 0, 0)).await.unwrap(),
            d2
        );
        assert_eq!(
            format_day_end(owner_day_end(&mut conn).await.unwrap()),
            "05:00"
        );
    }

    #[tokio::test]
    async fn owner_day_at_respects_custom_day_end_and_clamps_max() {
        let mut conn = setup_db().await;
        let d1 = jiff::civil::date(2026, 6, 10);
        let d2 = jiff::civil::date(2026, 6, 11);

        set_day_end(&mut conn, json!({"day_end": "03:00"})).await;
        assert_eq!(
            format_day_end(owner_day_end(&mut conn).await.unwrap()),
            "03:00"
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(2, 59, 0, 0)).await.unwrap(),
            d1
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(3, 0, 0, 0)).await.unwrap(),
            d2
        );

        // Values later than 06:00 are clamped to 06:00.
        set_day_end(&mut conn, json!({"day_end": "09:00"})).await;
        assert_eq!(
            format_day_end(owner_day_end(&mut conn).await.unwrap()),
            "06:00"
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(5, 59, 0, 0)).await.unwrap(),
            d1
        );
        assert_eq!(
            owner_day_at(&mut conn, d2.at(6, 0, 0, 0)).await.unwrap(),
            d2
        );

        // Malformed setting falls back to 05:00.
        set_day_end(&mut conn, json!({"day_end": "not-a-time"})).await;
        assert_eq!(
            format_day_end(owner_day_end(&mut conn).await.unwrap()),
            "05:00"
        );
    }
}
