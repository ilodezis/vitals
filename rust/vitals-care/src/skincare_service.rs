//! Skincare service, ported from `vitals/services/skincare_service.py`.
//!
//! The daily checklist flags drive the conflict engine, product checks derive
//! those flags, and "today" is the owner's routine day (`prefs.routine_today`).

use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use vitals_core::alerts_service;
use vitals_core::conflict_engine::{self, DomainResolver, Violation};
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::params;
use vitals_core::timeutils::{db_now, format_datetime};

pub const DOMAIN: &str = "skincare";

pub const FLAGS: &[&str] = &[
    "retinoid",
    "azelaic",
    "peel",
    "niacinamide_spf",
    "moisturizer",
    "vitamin_c",
    "benzoyl_peroxide",
];
/// The flags a product can be mapped to — the same set, public for the API.
pub const ACTIVE_FLAGS: &[&str] = FLAGS;

pub const SLOT_MORNING: &str = "morning";
pub const SLOT_EVENING: &str = "evening";
pub const SLOTS: &[&str] = &[SLOT_MORNING, SLOT_EVENING];

/// How far back the diary shows planned-vs-done.
pub const HISTORY_DAYS: i64 = 14;

/// A note is a line or two above a checklist, not a diary entry.
pub const NOTE_MAX_CHARS: usize = 500;

// ── Models ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkincareLog {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub retinoid: bool,
    pub azelaic: bool,
    pub peel: bool,
    pub niacinamide_spf: bool,
    pub moisturizer: bool,
    pub vitamin_c: bool,
    pub benzoyl_peroxide: bool,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkincareObservation {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub inflammation: Option<i64>,
    pub pih: Option<i64>,
    pub zone: Option<String>,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkincareProduct {
    pub id: i64,
    pub name: String,
    pub r#type: String,
    pub active_ingredient: Option<String>,
    pub description: Option<String>,
    pub usage_instructions: Option<String>,
    pub usage_morning: Option<String>,
    pub usage_evening: Option<String>,
    pub step: Option<i64>,
    pub default_time: String,
    pub schedule_days: Vec<i64>,
    pub active: bool,
    pub active_flag: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkincareCheck {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub product_id: Option<i64>,
    pub product_name: String,
    pub slot: String,
    pub active_flag: Option<String>,
    pub done_at: DateTime,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkincareNote {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub slot: String,
    pub text: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkincarePhoto {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub file_key: String,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

fn log_from_row(row: &DbRow) -> CoreResult<SkincareLog> {
    Ok(SkincareLog {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("skincare_logs.id missing".to_string()))?,
        date: row
            .date("date")
            .ok_or_else(|| CoreError::Db("skincare_logs.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        retinoid: row.opt_bool("retinoid").unwrap_or(false),
        azelaic: row.opt_bool("azelaic").unwrap_or(false),
        peel: row.opt_bool("peel").unwrap_or(false),
        niacinamide_spf: row.opt_bool("niacinamide_spf").unwrap_or(false),
        moisturizer: row.opt_bool("moisturizer").unwrap_or(false),
        vitamin_c: row.opt_bool("vitamin_c").unwrap_or(false),
        benzoyl_peroxide: row.opt_bool("benzoyl_peroxide").unwrap_or(false),
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn observation_from_row(row: &DbRow) -> CoreResult<SkincareObservation> {
    Ok(SkincareObservation {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("skincare_observations.id missing".to_string()))?,
        date: row
            .date("date")
            .ok_or_else(|| CoreError::Db("skincare_observations.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        inflammation: row.opt_int("inflammation"),
        pih: row.opt_int("pih"),
        zone: row.opt_str("zone"),
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn product_schedule_days(row: &DbRow) -> Vec<i64> {
    match row.opt_json("schedule_days") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .collect(),
        _ => Vec::new(),
    }
}

fn product_from_row(row: &DbRow) -> CoreResult<SkincareProduct> {
    Ok(SkincareProduct {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("skincare_products.id missing".to_string()))?,
        name: row
            .str("name")
            .ok_or_else(|| CoreError::Db("skincare_products.name missing".to_string()))?,
        r#type: row
            .str("type")
            .ok_or_else(|| CoreError::Db("skincare_products.type missing".to_string()))?,
        active_ingredient: row.opt_str("active_ingredient"),
        description: row.opt_str("description"),
        usage_instructions: row.opt_str("usage_instructions"),
        usage_morning: row.opt_str("usage_morning"),
        usage_evening: row.opt_str("usage_evening"),
        step: row.opt_int("step"),
        default_time: row
            .str("default_time")
            .unwrap_or_else(|| SLOT_EVENING.to_string()),
        schedule_days: product_schedule_days(row),
        active: row.opt_bool("active").unwrap_or(false),
        active_flag: row.opt_str("active_flag"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn check_from_row(row: &DbRow) -> CoreResult<SkincareCheck> {
    Ok(SkincareCheck {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("skincare_checks.id missing".to_string()))?,
        date: row
            .date("date")
            .ok_or_else(|| CoreError::Db("skincare_checks.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        product_id: row.opt_int("product_id"),
        product_name: row
            .str("product_name")
            .ok_or_else(|| CoreError::Db("skincare_checks.product_name missing".to_string()))?,
        slot: row
            .str("slot")
            .ok_or_else(|| CoreError::Db("skincare_checks.slot missing".to_string()))?,
        active_flag: row.opt_str("active_flag"),
        done_at: row
            .datetime("done_at")
            .ok_or_else(|| CoreError::Db("skincare_checks.done_at missing".to_string()))?,
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn note_from_row(row: &DbRow) -> CoreResult<SkincareNote> {
    Ok(SkincareNote {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("skincare_notes.id missing".to_string()))?,
        date: row
            .date("date")
            .ok_or_else(|| CoreError::Db("skincare_notes.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        slot: row
            .str("slot")
            .ok_or_else(|| CoreError::Db("skincare_notes.slot missing".to_string()))?,
        text: row
            .str("text")
            .ok_or_else(|| CoreError::Db("skincare_notes.text missing".to_string()))?,
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn photo_from_row(row: &DbRow) -> CoreResult<SkincarePhoto> {
    Ok(SkincarePhoto {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("skincare_photos.id missing".to_string()))?,
        date: row
            .date("date")
            .ok_or_else(|| CoreError::Db("skincare_photos.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        file_key: row
            .str("file_key")
            .ok_or_else(|| CoreError::Db("skincare_photos.file_key missing".to_string()))?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

// ── Routine day ──────────────────────────────────────────────────────────────

/// The routine day the skincare checklist is on right now.
pub async fn today(conn: &mut Conn) -> CoreResult<Date> {
    vitals_settings::prefs::routine_today(conn, None).await
}

// ── Checklist log ─────────────────────────────────────────────────────────────

pub async fn get_log(conn: &mut Conn, on_date: Date) -> CoreResult<Option<SkincareLog>> {
    let row = conn
        .query_one(
            "SELECT * FROM skincare_logs WHERE date = ? ORDER BY id LIMIT 1",
            params![on_date],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(log_from_row(&r)?)),
        None => Ok(None),
    }
}

/// Input to [`upsert_log`] (the seven checklist flags + optional note).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SkincareLogInput {
    pub retinoid: bool,
    pub azelaic: bool,
    pub peel: bool,
    pub niacinamide_spf: bool,
    pub moisturizer: bool,
    pub vitamin_c: bool,
    pub benzoyl_peroxide: bool,
    pub note: Option<String>,
    pub override_conflict: bool,
}

impl SkincareLogInput {
    fn proposed(&self) -> Value {
        json!({
            "retinoid": self.retinoid,
            "azelaic": self.azelaic,
            "peel": self.peel,
            "niacinamide_spf": self.niacinamide_spf,
            "moisturizer": self.moisturizer,
            "vitamin_c": self.vitamin_c,
            "benzoyl_peroxide": self.benzoyl_peroxide,
        })
    }
}

fn log_proposed(log: Option<&SkincareLog>, extra_flag: Option<&str>) -> Value {
    let (mut retinoid, mut azelaic, mut peel, mut spf, mut moist, mut vitc, mut bpo) = match log {
        Some(l) => (
            l.retinoid,
            l.azelaic,
            l.peel,
            l.niacinamide_spf,
            l.moisturizer,
            l.vitamin_c,
            l.benzoyl_peroxide,
        ),
        None => (false, false, false, false, false, false, false),
    };
    match extra_flag {
        Some("retinoid") => retinoid = true,
        Some("azelaic") => azelaic = true,
        Some("peel") => peel = true,
        Some("niacinamide_spf") => spf = true,
        Some("moisturizer") => moist = true,
        Some("vitamin_c") => vitc = true,
        Some("benzoyl_peroxide") => bpo = true,
        _ => {}
    }
    json!({
        "retinoid": retinoid,
        "azelaic": azelaic,
        "peel": peel,
        "niacinamide_spf": spf,
        "moisturizer": moist,
        "vitamin_c": vitc,
        "benzoyl_peroxide": bpo,
    })
}

pub async fn upsert_log(
    conn: &mut Conn,
    on_date: Date,
    input: &SkincareLogInput,
) -> CoreResult<SkincareLog> {
    let entity_ref = format!("skincare:{on_date}");
    conflict_engine::enforce(
        conn,
        DOMAIN,
        Some(input.proposed()),
        input.override_conflict,
        &entity_ref,
        false,
    )
    .await?;

    let now = db_now();
    if let Some(row) = get_log(conn, on_date).await? {
        let note = match &input.note {
            Some(n) => Some(n.clone()),
            None => row.note.clone(),
        };
        conn.execute(
            "UPDATE skincare_logs SET retinoid = ?, azelaic = ?, peel = ?, niacinamide_spf = ?, \
             moisturizer = ?, vitamin_c = ?, benzoyl_peroxide = ?, note = ?, updated_at = ? \
             WHERE id = ?",
            vec![
                input.retinoid.into(),
                input.azelaic.into(),
                input.peel.into(),
                input.niacinamide_spf.into(),
                input.moisturizer.into(),
                input.vitamin_c.into(),
                input.benzoyl_peroxide.into(),
                note.into(),
                now.into(),
                row.id.into(),
            ],
        )
        .await?;
        return get_log(conn, on_date)
            .await?
            .ok_or_else(|| CoreError::Db("updated skincare log missing".to_string()));
    }

    let id = conn
        .insert(
            "INSERT INTO skincare_logs \
             (date, domain, source, retinoid, azelaic, peel, niacinamide_spf, moisturizer, \
              vitamin_c, benzoyl_peroxide, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                on_date.into(),
                DOMAIN.into(),
                "manual".into(),
                input.retinoid.into(),
                input.azelaic.into(),
                input.peel.into(),
                input.niacinamide_spf.into(),
                input.moisturizer.into(),
                input.vitamin_c.into(),
                input.benzoyl_peroxide.into(),
                input.note.clone().into(),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    let row = conn
        .query_one("SELECT * FROM skincare_logs WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Db("inserted skincare log missing".to_string()))?;
    log_from_row(&row)
}

pub async fn list_logs(conn: &mut Conn) -> CoreResult<Vec<SkincareLog>> {
    let rows = conn
        .query_all("SELECT * FROM skincare_logs ORDER BY date DESC", vec![])
        .await?;
    rows.iter().map(log_from_row).collect()
}

pub async fn delete_log(conn: &mut Conn, log_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute("DELETE FROM skincare_logs WHERE id = ?", params![log_id])
        .await?;
    Ok(affected > 0)
}

// ── Observations ──────────────────────────────────────────────────────────────

pub async fn add_observation(
    conn: &mut Conn,
    on_date: Date,
    inflammation: Option<i64>,
    pih: Option<i64>,
    zone: Option<&str>,
    note: Option<&str>,
) -> CoreResult<SkincareObservation> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO skincare_observations \
             (date, domain, source, inflammation, pih, zone, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                on_date.into(),
                DOMAIN.into(),
                "manual".into(),
                SqlVal::int_opt(inflammation),
                SqlVal::int_opt(pih),
                SqlVal::text_opt(zone.map(str::to_string)),
                SqlVal::text_opt(note.map(str::to_string)),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    let row = conn
        .query_one(
            "SELECT * FROM skincare_observations WHERE id = ?",
            params![id],
        )
        .await?
        .ok_or_else(|| CoreError::Db("inserted skincare observation missing".to_string()))?;
    observation_from_row(&row)
}

pub async fn list_observations(conn: &mut Conn) -> CoreResult<Vec<SkincareObservation>> {
    let rows = conn
        .query_all(
            "SELECT * FROM skincare_observations ORDER BY date DESC, id DESC",
            vec![],
        )
        .await?;
    rows.iter().map(observation_from_row).collect()
}

/// History view rows for a date range, newest first, each series capped by
/// `limit` (MCP `get_skincare(view="history")` ordering).
pub async fn history_between(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> CoreResult<(
    Vec<SkincareCheck>,
    Vec<SkincareObservation>,
    Vec<SkincareLog>,
)> {
    let mut clauses: Vec<&str> = Vec::new();
    if start.is_some() {
        clauses.push("date >= ?");
    }
    if end.is_some() {
        clauses.push("date <= ?");
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let binds = || {
        let mut binds: Vec<SqlVal> = Vec::new();
        if let Some(start) = start {
            binds.push(SqlVal::from(start));
        }
        if let Some(end) = end {
            binds.push(SqlVal::from(end));
        }
        binds.push(SqlVal::from(limit));
        binds
    };

    let checks_sql = format!(
        "SELECT * FROM skincare_checks{where_sql} ORDER BY date DESC, slot, done_at LIMIT ?"
    );
    let checks_rows = conn.query_all(&checks_sql, binds()).await?;
    let checks = checks_rows
        .iter()
        .map(check_from_row)
        .collect::<CoreResult<Vec<_>>>()?;

    let observations_sql =
        format!("SELECT * FROM skincare_observations{where_sql} ORDER BY date DESC LIMIT ?");
    let observation_rows = conn.query_all(&observations_sql, binds()).await?;
    let observations = observation_rows
        .iter()
        .map(observation_from_row)
        .collect::<CoreResult<Vec<_>>>()?;

    let logs_sql = format!("SELECT * FROM skincare_logs{where_sql} ORDER BY date DESC LIMIT ?");
    let log_rows = conn.query_all(&logs_sql, binds()).await?;
    let logs = log_rows
        .iter()
        .map(log_from_row)
        .collect::<CoreResult<Vec<_>>>()?;

    Ok((checks, observations, logs))
}

pub async fn delete_observation(conn: &mut Conn, observation_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM skincare_observations WHERE id = ?",
            params![observation_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Conflict-engine resolver ──────────────────────────────────────────────────

/// Today's checklist flags as a single match item (empty list if no log yet).
pub async fn resolve_today(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let on_date = today(conn).await?;
    let Some(row) = get_log(conn, on_date).await? else {
        return Ok(vec![]);
    };
    Ok(vec![json!({
        "retinoid": row.retinoid,
        "azelaic": row.azelaic,
        "peel": row.peel,
        "niacinamide_spf": row.niacinamide_spf,
        "moisturizer": row.moisturizer,
        "vitamin_c": row.vitamin_c,
        "benzoyl_peroxide": row.benzoyl_peroxide,
    })])
}

/// [`DomainResolver`] adapter for the conflict engine.
pub struct SkincareResolver;

#[async_trait]
impl DomainResolver for SkincareResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        resolve_today(conn).await
    }
}

/// Register the skincare resolver with the core conflict engine.
pub fn register_resolver() {
    conflict_engine::register_domain_resolver(DOMAIN, std::sync::Arc::new(SkincareResolver));
}

// ── The day's plan and what was done ─────────────────────────────────────────

/// The catalog's weekday numbering: Monday=1 … Saturday=6, Sunday=0 (JS getDay).
pub fn schedule_weekday(on_date: Date) -> i64 {
    on_date.weekday().to_sunday_zero_offset() as i64
}

/// Is `product` planned for `slot` on `on_date`?
pub fn scheduled_in(product: &SkincareProduct, on_date: Date, slot: &str) -> bool {
    if !product.active {
        return false;
    }
    if !product.schedule_days.contains(&schedule_weekday(on_date)) {
        return false;
    }
    let time = if product.default_time.is_empty() {
        SLOT_EVENING
    } else {
        product.default_time.as_str()
    };
    time == "both" || time == slot
}

/// Clean a flag against the known active flags; unknown values become `None`.
pub fn clean_flag(flag: Option<&str>) -> Option<&'static str> {
    let flag = flag?;
    FLAGS.iter().copied().find(|f| *f == flag)
}

/// How to apply `product` in `slot`: that slot's own instructions, else the
/// general ones.
pub fn how_to(product: &SkincareProduct, slot: &str) -> Option<String> {
    let own = if slot == SLOT_MORNING {
        product.usage_morning.as_deref()
    } else {
        product.usage_evening.as_deref()
    };
    let text = own
        .filter(|s| !s.is_empty())
        .or(product.usage_instructions.as_deref())
        .unwrap_or("");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub async fn checks_between(
    conn: &mut Conn,
    start: Date,
    end: Date,
) -> CoreResult<Vec<SkincareCheck>> {
    let rows = conn
        .query_all(
            "SELECT * FROM skincare_checks WHERE date >= ? AND date <= ? ORDER BY date, done_at",
            params![start, end],
        )
        .await?;
    rows.iter().map(check_from_row).collect()
}

pub async fn notes_between(
    conn: &mut Conn,
    start: Date,
    end: Date,
) -> CoreResult<Vec<SkincareNote>> {
    let rows = conn
        .query_all(
            "SELECT * FROM skincare_notes WHERE date >= ? AND date <= ? ORDER BY id",
            params![start, end],
        )
        .await?;
    rows.iter().map(note_from_row).collect()
}

/// `{slot: [item, …], "notes": {slot: text}}` for one day.
pub fn plan_from(
    products: &[SkincareProduct],
    checks: &[SkincareCheck],
    on_date: Date,
    notes: &[SkincareNote],
) -> Value {
    let day_checks: Vec<&SkincareCheck> = checks.iter().filter(|c| c.date == on_date).collect();
    let mut plan = Map::new();
    for slot in SLOTS {
        let mut done: Vec<&SkincareCheck> = day_checks
            .iter()
            .copied()
            .filter(|c| c.slot == *slot)
            .collect();
        let mut items: Vec<Value> = Vec::new();
        for p in products {
            if !scheduled_in(p, on_date, slot) {
                continue;
            }
            let check = done
                .iter()
                .position(|c| c.product_id == Some(p.id))
                .map(|idx| done.remove(idx));
            let (is_done, done_at) = match check {
                Some(c) => (true, Some(format_datetime(c.done_at))),
                None => (false, None),
            };
            items.push(json!({
                "product_id": p.id,
                "name": p.name,
                "type": p.r#type,
                "flag": clean_flag(p.active_flag.as_deref()),
                "how": how_to(p, slot),
                "planned": true,
                "done": is_done,
                "done_at": done_at,
            }));
        }
        for check in done {
            let product = check
                .product_id
                .and_then(|pid| products.iter().find(|p| p.id == pid));
            items.push(json!({
                "product_id": check.product_id,
                "name": check.product_name,
                "type": product.map(|p| p.r#type.clone()),
                "flag": clean_flag(check.active_flag.as_deref()),
                "how": product.and_then(|p| how_to(p, slot)),
                "planned": false,
                "done": true,
                "done_at": format_datetime(check.done_at),
            }));
        }
        plan.insert(slot.to_string(), Value::Array(items));
    }
    let mut note_map = Map::new();
    for n in notes {
        if n.date == on_date && SLOTS.contains(&n.slot.as_str()) {
            note_map.insert(n.slot.clone(), Value::String(n.text.clone()));
        }
    }
    plan.insert("notes".to_string(), Value::Object(note_map));
    Value::Object(plan)
}

/// The day's routine, slot by slot, each item with whether it was done, plus
/// the day's notes.
pub async fn plan_for(conn: &mut Conn, on_date: Date) -> CoreResult<Value> {
    let products = list_products(conn, true).await?;
    let checks = checks_between(conn, on_date, on_date).await?;
    let notes = notes_between(conn, on_date, on_date).await?;
    Ok(plan_from(&products, &checks, on_date, &notes))
}

/// `[{"date", "morning", "evening", "notes"}, …]` for every day from `end` back
/// to `start` (both inclusive), newest first.
pub async fn plans_between(conn: &mut Conn, start: Date, end: Date) -> CoreResult<Vec<Value>> {
    let products = list_products(conn, true).await?;
    let checks = checks_between(conn, start, end).await?;
    let notes = notes_between(conn, start, end).await?;
    let mut out = Vec::new();
    if start > end {
        return Ok(out);
    }
    let mut day = end;
    loop {
        let plan = plan_from(&products, &checks, day, &notes);
        let mut obj = Map::new();
        obj.insert("date".to_string(), Value::String(day.to_string()));
        if let Value::Object(m) = plan {
            for (k, v) in m {
                obj.insert(k, v);
            }
        }
        out.push(Value::Object(obj));
        if day == start {
            break;
        }
        day -= 1.day();
    }
    Ok(out)
}

/// Planned vs done for the last `days` days before `end` (exclusive), newest
/// first. Starts no earlier than the first tick ever recorded.
pub async fn history(conn: &mut Conn, end: Option<Date>, days: i64) -> CoreResult<Vec<Value>> {
    let end = match end {
        Some(d) => d,
        None => today(conn).await?,
    };
    let first = conn
        .query_one(
            "SELECT date FROM skincare_checks ORDER BY date LIMIT 1",
            vec![],
        )
        .await?
        .and_then(|r| r.date("date"));
    let Some(first) = first else {
        return Ok(vec![]);
    };
    let window_start = end - days.days();
    let start = if first > window_start {
        first
    } else {
        window_start
    };
    if start >= end {
        return Ok(vec![]);
    }
    let end_inclusive = end - 1.day();
    let products = list_products(conn, true).await?;
    let checks = checks_between(conn, start, end_inclusive).await?;
    let notes = notes_between(conn, start, end_inclusive).await?;
    let mut out = Vec::new();
    let mut day = end_inclusive;
    loop {
        let plan = plan_from(&products, &checks, day, &notes);
        let has_items = plan
            .get("morning")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false)
            || plan
                .get("evening")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
        if has_items {
            let mut obj = Map::new();
            obj.insert("date".to_string(), Value::String(day.to_string()));
            for key in ["morning", "evening", "notes"] {
                if let Some(v) = plan.get(key) {
                    obj.insert(key.to_string(), v.clone());
                }
            }
            out.push(Value::Object(obj));
        }
        if day == start {
            break;
        }
        day -= 1.day();
    }
    Ok(out)
}

async fn get_check(
    conn: &mut Conn,
    on_date: Date,
    product_id: i64,
    slot: &str,
) -> CoreResult<Option<SkincareCheck>> {
    let row = conn
        .query_one(
            "SELECT * FROM skincare_checks WHERE date = ? AND product_id = ? AND slot = ? LIMIT 1",
            params![on_date, product_id, slot],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(check_from_row(&r)?)),
        None => Ok(None),
    }
}

fn update_log_flag_sql(flag: &str) -> Option<&'static str> {
    Some(match flag {
        "retinoid" => "UPDATE skincare_logs SET retinoid = ?, updated_at = ? WHERE id = ?",
        "azelaic" => "UPDATE skincare_logs SET azelaic = ?, updated_at = ? WHERE id = ?",
        "peel" => "UPDATE skincare_logs SET peel = ?, updated_at = ? WHERE id = ?",
        "niacinamide_spf" => {
            "UPDATE skincare_logs SET niacinamide_spf = ?, updated_at = ? WHERE id = ?"
        }
        "moisturizer" => "UPDATE skincare_logs SET moisturizer = ?, updated_at = ? WHERE id = ?",
        "vitamin_c" => "UPDATE skincare_logs SET vitamin_c = ?, updated_at = ? WHERE id = ?",
        "benzoyl_peroxide" => {
            "UPDATE skincare_logs SET benzoyl_peroxide = ?, updated_at = ? WHERE id = ?"
        }
        _ => return None,
    })
}

fn set_log_flag_in_memory(log: &mut SkincareLog, flag: &str, value: bool) {
    match flag {
        "retinoid" => log.retinoid = value,
        "azelaic" => log.azelaic = value,
        "peel" => log.peel = value,
        "niacinamide_spf" => log.niacinamide_spf = value,
        "moisturizer" => log.moisturizer = value,
        "vitamin_c" => log.vitamin_c = value,
        "benzoyl_peroxide" => log.benzoyl_peroxide = value,
        _ => {}
    }
}

fn proposed_from_log(log: &SkincareLog) -> Value {
    json!({
        "retinoid": log.retinoid,
        "azelaic": log.azelaic,
        "peel": log.peel,
        "niacinamide_spf": log.niacinamide_spf,
        "moisturizer": log.moisturizer,
        "vitamin_c": log.vitamin_c,
        "benzoyl_peroxide": log.benzoyl_peroxide,
    })
}

fn empty_log(on_date: Date, source: &str) -> SkincareLog {
    SkincareLog {
        id: 0,
        date: on_date,
        domain: DOMAIN.to_string(),
        source: source.to_string(),
        retinoid: false,
        azelaic: false,
        peel: false,
        niacinamide_spf: false,
        moisturizer: false,
        vitamin_c: false,
        benzoyl_peroxide: false,
        note: None,
        created_at: None,
        updated_at: None,
    }
}

/// Tick or untick one product in one slot. Idempotent either way; a conflicting
/// tick is blocked unless `override_conflict`.
pub async fn set_check(
    conn: &mut Conn,
    on_date: Date,
    product_id: i64,
    slot: &str,
    done: bool,
    override_conflict: bool,
    source: &str,
) -> CoreResult<Vec<Violation>> {
    if !SLOTS.contains(&slot) {
        return Err(CoreError::Validation(format!("unknown slot: {slot}")));
    }
    let existing = get_check(conn, on_date, product_id, slot).await?;

    if !done {
        let Some(existing) = existing else {
            return Ok(vec![]);
        };
        let flag = clean_flag(existing.active_flag.as_deref()).map(str::to_string);
        conn.execute(
            "DELETE FROM skincare_checks WHERE id = ?",
            params![existing.id],
        )
        .await?;
        if let Some(flag) = flag {
            clear_flag_if_unused(conn, on_date, &flag).await?;
        }
        return Ok(vec![]);
    }

    if existing.is_some() {
        return Ok(vec![]);
    }
    let Some(product) = get_product(conn, product_id).await? else {
        return Err(CoreError::NotFound(format!(
            "no skincare product {product_id}"
        )));
    };

    let flag = clean_flag(product.active_flag.as_deref()).map(str::to_string);
    let mut violations = Vec::new();
    let now = db_now();

    if let Some(flag) = flag.as_deref() {
        let log = get_log(conn, on_date).await?;
        let already = log
            .as_ref()
            .map(|l| log_flag_value(l, flag))
            .unwrap_or(false);
        if !already {
            let proposed = log_proposed(log.as_ref(), Some(flag));
            let entity_ref = format!("skincare:{on_date}");
            violations = conflict_engine::enforce(
                conn,
                DOMAIN,
                Some(proposed),
                override_conflict,
                &entity_ref,
                false,
            )
            .await?;
        }
    }

    let inserted = conn
        .execute(
            "INSERT INTO skincare_checks \
             (date, domain, source, product_id, product_name, slot, active_flag, done_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (date, product_id, slot) DO NOTHING",
            vec![
                on_date.into(),
                DOMAIN.into(),
                source.into(),
                product.id.into(),
                product.name.clone().into(),
                slot.into(),
                SqlVal::text_opt(flag.clone()),
                now.into(),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    if inserted == 0 {
        return Ok(vec![]);
    }

    if let Some(flag) = flag.as_deref() {
        let log = get_log(conn, on_date).await?;
        let already = log
            .as_ref()
            .map(|l| log_flag_value(l, flag))
            .unwrap_or(false);
        if !already {
            if log.is_none() {
                insert_log_with_flag(conn, on_date, source, flag, now).await?;
            } else if let Some(l) = log.as_ref() {
                if let Some(sql) = update_log_flag_sql(flag) {
                    conn.execute(sql, params![true, now, l.id]).await?;
                }
            }
        }
    }

    Ok(violations)
}

fn log_flag_value(log: &SkincareLog, flag: &str) -> bool {
    match flag {
        "retinoid" => log.retinoid,
        "azelaic" => log.azelaic,
        "peel" => log.peel,
        "niacinamide_spf" => log.niacinamide_spf,
        "moisturizer" => log.moisturizer,
        "vitamin_c" => log.vitamin_c,
        "benzoyl_peroxide" => log.benzoyl_peroxide,
        _ => false,
    }
}

async fn insert_log_with_flag(
    conn: &mut Conn,
    on_date: Date,
    source: &str,
    flag: &str,
    now: DateTime,
) -> CoreResult<i64> {
    let f = |name: &str| flag == name;
    conn.insert(
        "INSERT INTO skincare_logs \
         (date, domain, source, retinoid, azelaic, peel, niacinamide_spf, moisturizer, \
          vitamin_c, benzoyl_peroxide, note, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            on_date.into(),
            DOMAIN.into(),
            source.into(),
            f("retinoid").into(),
            f("azelaic").into(),
            f("peel").into(),
            f("niacinamide_spf").into(),
            f("moisturizer").into(),
            f("vitamin_c").into(),
            f("benzoyl_peroxide").into(),
            SqlVal::NullText,
            now.into(),
            now.into(),
        ],
    )
    .await
}

/// Drop `flag` from the day's log unless another tick still sets it; a log left
/// with nothing on it and no note is removed.
async fn clear_flag_if_unused(conn: &mut Conn, on_date: Date, flag: &str) -> CoreResult<()> {
    let still = conn
        .query_one(
            "SELECT id FROM skincare_checks WHERE date = ? AND active_flag = ? LIMIT 1",
            params![on_date, flag],
        )
        .await?;
    if still.is_some() {
        return Ok(());
    }
    let Some(mut log) = get_log(conn, on_date).await? else {
        return Ok(());
    };
    let now = db_now();
    if let Some(sql) = update_log_flag_sql(flag) {
        conn.execute(sql, params![false, now, log.id]).await?;
    }
    set_log_flag_in_memory(&mut log, flag, false);
    let any_flag = log.retinoid
        || log.azelaic
        || log.peel
        || log.niacinamide_spf
        || log.moisturizer
        || log.vitamin_c
        || log.benzoyl_peroxide;
    let has_note = log.note.as_deref().is_some_and(|n| !n.is_empty());
    if !any_flag && !has_note {
        conn.execute("DELETE FROM skincare_logs WHERE id = ?", params![log.id])
            .await?;
    }
    Ok(())
}

/// Tick everything planned for `slot` that is still open.
pub async fn complete_slot(
    conn: &mut Conn,
    on_date: Date,
    slot: &str,
    override_conflict: bool,
    source: &str,
) -> CoreResult<Vec<Violation>> {
    if !SLOTS.contains(&slot) {
        return Err(CoreError::Validation(format!("unknown slot: {slot}")));
    }
    let products = list_products(conn, true).await?;
    let checks = checks_between(conn, on_date, on_date).await?;
    let existing_ids: std::collections::HashSet<i64> = checks
        .iter()
        .filter(|c| c.slot == slot)
        .filter_map(|c| c.product_id)
        .collect();
    let open_products: Vec<&SkincareProduct> = products
        .iter()
        .filter(|p| scheduled_in(p, on_date, slot) && !existing_ids.contains(&p.id))
        .collect();
    if open_products.is_empty() {
        return Ok(vec![]);
    }

    let existing_log = get_log(conn, on_date).await?;
    let mut next_log = existing_log
        .clone()
        .unwrap_or_else(|| empty_log(on_date, source));
    let mut log_changed = false;
    for product in &open_products {
        if let Some(flag) = clean_flag(product.active_flag.as_deref()) {
            if !log_flag_value(&next_log, flag) {
                set_log_flag_in_memory(&mut next_log, flag, true);
                log_changed = true;
            }
        }
    }

    let violations = if log_changed {
        let entity_ref = format!("skincare:{on_date}");
        conflict_engine::enforce(
            conn,
            DOMAIN,
            Some(proposed_from_log(&next_log)),
            override_conflict,
            &entity_ref,
            false,
        )
        .await?
    } else {
        vec![]
    };

    let now = db_now();
    let mut any_inserted = false;
    for product in &open_products {
        let flag = clean_flag(product.active_flag.as_deref()).map(str::to_string);
        let inserted = conn
            .execute(
                "INSERT INTO skincare_checks \
                 (date, domain, source, product_id, product_name, slot, active_flag, done_at, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (date, product_id, slot) DO NOTHING",
                vec![
                    on_date.into(),
                    DOMAIN.into(),
                    source.into(),
                    product.id.into(),
                    product.name.clone().into(),
                    slot.into(),
                    SqlVal::text_opt(flag),
                    now.into(),
                    now.into(),
                    now.into(),
                ],
            )
            .await?;
        if inserted > 0 {
            any_inserted = true;
        }
    }

    if any_inserted && log_changed {
        if let Some(existing) = existing_log {
            conn.execute(
                "UPDATE skincare_logs SET retinoid = ?, azelaic = ?, peel = ?, niacinamide_spf = ?, \
                 moisturizer = ?, vitamin_c = ?, benzoyl_peroxide = ?, updated_at = ? WHERE id = ?",
                vec![
                    next_log.retinoid.into(),
                    next_log.azelaic.into(),
                    next_log.peel.into(),
                    next_log.niacinamide_spf.into(),
                    next_log.moisturizer.into(),
                    next_log.vitamin_c.into(),
                    next_log.benzoyl_peroxide.into(),
                    now.into(),
                    existing.id.into(),
                ],
            )
            .await?;
        } else {
            conn.execute(
                "INSERT INTO skincare_logs \
                 (date, domain, source, retinoid, azelaic, peel, niacinamide_spf, moisturizer, \
                  vitamin_c, benzoyl_peroxide, note, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                vec![
                    on_date.into(),
                    DOMAIN.into(),
                    source.into(),
                    next_log.retinoid.into(),
                    next_log.azelaic.into(),
                    next_log.peel.into(),
                    next_log.niacinamide_spf.into(),
                    next_log.moisturizer.into(),
                    next_log.vitamin_c.into(),
                    next_log.benzoyl_peroxide.into(),
                    SqlVal::NullText,
                    now.into(),
                    now.into(),
                ],
            )
            .await?;
        }
    }

    Ok(violations)
}

// ── Notes on a slot of a day ─────────────────────────────────────────────────

/// Write the note on `slot` of `on_date`, replacing any there. Empty text
/// removes it (returns `None`).
pub async fn set_note(
    conn: &mut Conn,
    on_date: Date,
    slot: &str,
    text: Option<&str>,
    source: &str,
) -> CoreResult<Option<SkincareNote>> {
    if !SLOTS.contains(&slot) {
        return Err(CoreError::Validation(format!("unknown slot: {slot}")));
    }
    let text = text.unwrap_or("").trim();
    if text.chars().count() > NOTE_MAX_CHARS {
        return Err(CoreError::Validation(format!(
            "a note is at most {NOTE_MAX_CHARS} characters"
        )));
    }
    let row = conn
        .query_one(
            "SELECT * FROM skincare_notes WHERE date = ? AND slot = ? LIMIT 1",
            params![on_date, slot],
        )
        .await?;
    let existing = match row {
        Some(r) => Some(note_from_row(&r)?),
        None => None,
    };
    if text.is_empty() {
        if let Some(existing) = existing {
            conn.execute(
                "DELETE FROM skincare_notes WHERE id = ?",
                params![existing.id],
            )
            .await?;
        }
        return Ok(None);
    }
    let now = db_now();
    let id = if let Some(existing) = existing {
        conn.execute(
            "UPDATE skincare_notes SET text = ?, source = ?, updated_at = ? WHERE id = ?",
            params![text, source, now, existing.id],
        )
        .await?;
        existing.id
    } else {
        conn.insert(
            "INSERT INTO skincare_notes \
             (date, domain, source, slot, text, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![on_date, DOMAIN, source, slot, text, now, now],
        )
        .await?
    };
    let row = conn
        .query_one("SELECT * FROM skincare_notes WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Db("saved skincare note missing".to_string()))?;
    Ok(Some(note_from_row(&row)?))
}

// ── Face photo diary ──────────────────────────────────────────────────────────

pub async fn add_photo(
    conn: &mut Conn,
    on_date: Date,
    file_key: &str,
    note: Option<&str>,
) -> CoreResult<SkincarePhoto> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO skincare_photos \
             (date, domain, source, file_key, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                on_date,
                DOMAIN,
                "manual",
                file_key,
                note.map(str::to_string),
                now,
                now
            ],
        )
        .await?;
    let row = conn
        .query_one("SELECT * FROM skincare_photos WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Db("inserted skincare photo missing".to_string()))?;
    photo_from_row(&row)
}

pub async fn list_photos(conn: &mut Conn) -> CoreResult<Vec<SkincarePhoto>> {
    let rows = conn
        .query_all(
            "SELECT * FROM skincare_photos ORDER BY date DESC, id DESC",
            vec![],
        )
        .await?;
    rows.iter().map(photo_from_row).collect()
}

/// Delete a photo row, returning its `file_key` (or `None` when no such row).
pub async fn delete_photo(conn: &mut Conn, photo_id: i64) -> CoreResult<Option<String>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM skincare_photos WHERE id = ?",
            params![photo_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let photo = photo_from_row(&row)?;
    conn.execute(
        "DELETE FROM skincare_photos WHERE id = ?",
        params![photo_id],
    )
    .await?;
    Ok(Some(photo.file_key))
}

// ── Skincare Products CRUD ───────────────────────────────────────────────────

/// Input for creating or updating a skincare product.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProductInput {
    pub name: String,
    pub r#type: String,
    pub active_ingredient: Option<String>,
    pub description: Option<String>,
    pub usage_instructions: Option<String>,
    pub default_time: String,
    pub schedule_days: Vec<i64>,
    pub active: bool,
    pub active_flag: Option<String>,
    pub usage_morning: Option<String>,
    pub usage_evening: Option<String>,
    pub step: Option<i64>,
}

impl Default for ProductInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            r#type: String::new(),
            active_ingredient: None,
            description: None,
            usage_instructions: None,
            default_time: SLOT_EVENING.to_string(),
            schedule_days: Vec::new(),
            active: true,
            active_flag: None,
            usage_morning: None,
            usage_evening: None,
            step: None,
        }
    }
}

impl ProductInput {
    pub fn new(name: impl Into<String>, r#type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            r#type: r#type.into(),
            ..Default::default()
        }
    }
}

pub async fn get_product(conn: &mut Conn, product_id: i64) -> CoreResult<Option<SkincareProduct>> {
    let row = conn
        .query_one(
            "SELECT * FROM skincare_products WHERE id = ?",
            params![product_id],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(product_from_row(&r)?)),
        None => Ok(None),
    }
}

pub async fn list_products(conn: &mut Conn, active_only: bool) -> CoreResult<Vec<SkincareProduct>> {
    let rows = if active_only {
        conn.query_all(
            "SELECT * FROM skincare_products WHERE active = ? \
             ORDER BY active DESC, CASE WHEN step IS NULL THEN 1 ELSE 0 END ASC, step ASC, name ASC",
            params![true],
        )
        .await?
    } else {
        conn.query_all(
            "SELECT * FROM skincare_products \
             ORDER BY active DESC, CASE WHEN step IS NULL THEN 1 ELSE 0 END ASC, step ASC, name ASC",
            vec![],
        )
        .await?
    };
    rows.iter().map(product_from_row).collect()
}

pub async fn add_product(conn: &mut Conn, input: &ProductInput) -> CoreResult<SkincareProduct> {
    let now = db_now();
    let flag = clean_flag(input.active_flag.as_deref()).map(str::to_string);
    let id = conn
        .insert(
            "INSERT INTO skincare_products \
             (name, type, active_ingredient, description, usage_instructions, usage_morning, \
              usage_evening, step, default_time, schedule_days, active, active_flag, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                input.name.clone().into(),
                input.r#type.clone().into(),
                input.active_ingredient.clone().into(),
                input.description.clone().into(),
                input.usage_instructions.clone().into(),
                input.usage_morning.clone().into(),
                input.usage_evening.clone().into(),
                SqlVal::int_opt(input.step),
                input.default_time.clone().into(),
                SqlVal::Json(json!(input.schedule_days)),
                input.active.into(),
                SqlVal::text_opt(flag),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    get_product(conn, id)
        .await?
        .ok_or_else(|| CoreError::Db("inserted skincare product missing".to_string()))
}

pub async fn update_product(
    conn: &mut Conn,
    product_id: i64,
    input: &ProductInput,
) -> CoreResult<Option<SkincareProduct>> {
    if get_product(conn, product_id).await?.is_none() {
        return Ok(None);
    }
    let now = db_now();
    let flag = clean_flag(input.active_flag.as_deref()).map(str::to_string);
    conn.execute(
        "UPDATE skincare_products SET name = ?, type = ?, active_ingredient = ?, \
         description = ?, usage_instructions = ?, usage_morning = ?, usage_evening = ?, \
         step = ?, default_time = ?, schedule_days = ?, active = ?, active_flag = ?, \
         updated_at = ? WHERE id = ?",
        vec![
            input.name.clone().into(),
            input.r#type.clone().into(),
            input.active_ingredient.clone().into(),
            input.description.clone().into(),
            input.usage_instructions.clone().into(),
            input.usage_morning.clone().into(),
            input.usage_evening.clone().into(),
            SqlVal::int_opt(input.step),
            input.default_time.clone().into(),
            SqlVal::Json(json!(input.schedule_days)),
            input.active.into(),
            SqlVal::text_opt(flag),
            now.into(),
            product_id.into(),
        ],
    )
    .await?;
    get_product(conn, product_id).await
}

pub async fn delete_product(conn: &mut Conn, product_id: i64) -> CoreResult<bool> {
    if get_product(conn, product_id).await?.is_none() {
        return Ok(false);
    }
    // Explicit SET NULL keeps history readable on SQLite (PY foreign_keys=OFF)
    // as well as on PostgreSQL.
    conn.execute(
        "UPDATE skincare_checks SET product_id = NULL WHERE product_id = ?",
        params![product_id],
    )
    .await?;
    conn.execute(
        "DELETE FROM skincare_products WHERE id = ?",
        params![product_id],
    )
    .await?;
    Ok(true)
}

/// Backfill keyword guess for a skincare product's `active_flag`
/// (migration 0038 semantics: first match wins over all supplied texts).
pub fn guess_flag(texts: &[Option<&str>]) -> Option<&'static str> {
    const FLAG_KEYWORDS: &[(&str, &[&str])] = &[
        (
            "retinoid",
            &[
                "ретино",
                "адапален",
                "третиноин",
                "дифферин",
                "retino",
                "adapalene",
                "tretinoin",
            ],
        ),
        ("azelaic", &["азела", "azela"]),
        ("benzoyl_peroxide", &["бензоил", "benzoyl"]),
        ("peel", &["пилинг", "aha", "bha", "peel"]),
        (
            "vitamin_c",
            &["витамин c", "витамин с", "аскорб", "vitamin c", "ascorb"],
        ),
        ("niacinamide_spf", &["ниацинамид", "spf", "niacinamide"]),
        ("moisturizer", &["увлажн", "крем", "moistur", "cream"]),
    ];
    let haystack = texts
        .iter()
        .filter_map(|t| *t)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    for (flag, words) in FLAG_KEYWORDS {
        if words.iter().any(|w| haystack.contains(w)) {
            return Some(flag);
        }
    }
    None
}

// ── Full view collection for API / UI ─────────────────────────────────────────

/// Collect everything needed by the Skincare dashboard in one round-trip.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    let products = list_products(conn, false).await?;
    let logs = list_logs(conn).await?;
    let observations = list_observations(conn).await?;
    let today_d = today(conn).await?;
    let today_l = get_log(conn, today_d).await?;
    let active_alerts = alerts_service::list_active(conn, Some(DOMAIN)).await?;
    let rule_rows = conn
        .query_all(
            "SELECT * FROM conflict_rules WHERE active = ? AND (domain_a = ? OR domain_b = ?)",
            params![true, DOMAIN, DOMAIN],
        )
        .await?;

    let prods_data: Vec<Value> = products
        .iter()
        .map(|p| {
            let days = json!(p.schedule_days);
            json!({
                "id": p.id,
                "name": p.name,
                "type": p.r#type,
                "active_ingredient": p.active_ingredient,
                "ing": p.active_ingredient,
                "description": p.description,
                "desc": p.description,
                "usage_instructions": p.usage_instructions,
                "use": p.usage_instructions,
                "usage_morning": p.usage_morning,
                "usage_evening": p.usage_evening,
                "step": p.step,
                "default_time": p.default_time,
                "time": p.default_time,
                "schedule_days": days,
                "days": days,
                "active": p.active,
                "on": p.active,
                "active_flag": clean_flag(p.active_flag.as_deref()),
            })
        })
        .collect();

    let log_json = |l: &SkincareLog| -> Value {
        json!({
            "id": l.id,
            "date": l.date.to_string(),
            "retinoid": l.retinoid,
            "azelaic": l.azelaic,
            "peel": l.peel,
            "niacinamide_spf": l.niacinamide_spf,
            "moisturizer": l.moisturizer,
            "vitamin_c": l.vitamin_c,
            "benzoyl_peroxide": l.benzoyl_peroxide,
            "note": l.note,
        })
    };
    let logs_data: Vec<Value> = logs.iter().map(log_json).collect();
    let obs_data: Vec<Value> = observations
        .iter()
        .map(|o| {
            json!({
                "id": o.id,
                "date": o.date.to_string(),
                "inflammation": o.inflammation,
                "inf": o.inflammation,
                "pih": o.pih,
                "zone": o.zone,
                "note": o.note,
            })
        })
        .collect();
    let rules_data: Vec<Value> = rule_rows
        .iter()
        .map(|r| {
            let severity = r.str("severity").unwrap_or_default();
            let category = r.opt_str("category").filter(|c| !c.is_empty());
            json!({
                "id": r.int("id"),
                "code": r.opt_str("code"),
                "severity": severity,
                "sev": severity,
                "kind": category.unwrap_or_else(|| "other".to_string()),
                "msg": r.str("message").unwrap_or_default(),
                "hard": severity == "block",
            })
        })
        .collect();
    let today_log_data = today_l.as_ref().map(log_json);
    let active_prods = prods_data
        .iter()
        .filter(|p| p.get("active").and_then(Value::as_bool) == Some(true))
        .count();

    let photos_rows = list_photos(conn).await?;
    let mut photos_data = Vec::with_capacity(photos_rows.len());
    for ph in &photos_rows {
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(ph.id));
        obj.insert("date".to_string(), Value::String(ph.date.to_string()));
        let urls = serde_json::to_value(vitals_media::photo_derivatives::photo_urls(&ph.file_key))
            .unwrap_or_else(|_| json!({}));
        if let Value::Object(map) = urls {
            for (k, v) in map {
                obj.insert(k, v);
            }
        }
        obj.insert("note".to_string(), json!(ph.note));
        photos_data.push(Value::Object(obj));
    }

    let alerts: Vec<Value> = active_alerts
        .iter()
        .map(|a| {
            json!({
                "id": a.int("id"),
                "domain": a.str("domain"),
                "severity": a.str("severity"),
                "alert_key": a.str("alert_key"),
                "message": a.str("message"),
                "created_at": a.datetime("created_at").map(format_datetime),
            })
        })
        .collect();

    let plan = plan_for(conn, today_d).await?;
    let hist = history(conn, Some(today_d), HISTORY_DAYS).await?;

    Ok(json!({
        "products": prods_data,
        "active_count": active_prods,
        "total_count": prods_data.len(),
        "today_log": today_log_data,
        "logs": logs_data,
        "observations": obs_data,
        "rules": rules_data,
        "alerts": alerts,
        "today": today_d.to_string(),
        "plan": plan,
        "history": hist,
        "photos": photos_data,
        "flags": ACTIVE_FLAGS,
    }))
}
