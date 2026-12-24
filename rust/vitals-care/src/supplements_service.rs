//! Supplements catalog service, ported from `vitals/services/supplements_service.py`.
//!
//! Reference catalog only (no daily logging). Active rows are exposed to the
//! conflict engine via [`resolve_active`], and every path that switches a
//! supplement on or off writes the start/stop history in `supplement_periods`.

use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use vitals_core::conflict_catalog;
use vitals_core::conflict_engine::{self, DomainResolver};
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n::t;
use vitals_core::params;
use vitals_core::timeutils::{db_now, format_datetime, today_local};

pub const DOMAIN: &str = "supplements";

const EVIDENCE_TIERS: &[&str] = &["A", "B", "C"];

// ── Models ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Supplement {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub name: String,
    pub key: String,
    pub dose: Option<String>,
    pub timing: Option<String>,
    pub evidence: Option<String>,
    pub active: bool,
    pub contraindications: Option<String>,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupplementPeriod {
    pub id: i64,
    pub supplement_id: i64,
    pub end_date: Option<Date>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SwitchEvent {
    pub date: Date,
    pub kind: String,
    pub supplement_id: i64,
    pub name: String,
    pub inferred: bool,
    pub period_id: i64,
}

impl SwitchEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "date": self.date.to_string(),
            "kind": self.kind,
            "supplement_id": self.supplement_id,
            "name": self.name,
            "inferred": self.inferred,
            "period_id": self.period_id,
        })
    }
}

fn supplement_from_row(row: &DbRow) -> CoreResult<Supplement> {
    Ok(Supplement {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("supplements.id missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        name: row
            .str("name")
            .ok_or_else(|| CoreError::Db("supplements.name missing".to_string()))?,
        key: row
            .str("key")
            .ok_or_else(|| CoreError::Db("supplements.key missing".to_string()))?,
        dose: row.opt_str("dose"),
        timing: row.opt_str("timing"),
        evidence: row.opt_str("evidence"),
        active: row.opt_bool("active").unwrap_or(false),
        contraindications: row.opt_str("contraindications"),
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn period_from_row(row: &DbRow) -> CoreResult<SupplementPeriod> {
    Ok(SupplementPeriod {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("supplement_periods.id missing".to_string()))?,
        supplement_id: row
            .int("supplement_id")
            .ok_or_else(|| CoreError::Db("supplement_periods.supplement_id missing".to_string()))?,
        end_date: row.opt_date("end_date"),
        date: row
            .date("date")
            .ok_or_else(|| CoreError::Db("supplement_periods.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

// ── Pure helpers ─────────────────────────────────────────────────────────────

fn translit_char(ch: char) -> Option<&'static str> {
    Some(match ch {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' => "g",
        'д' => "d",
        'е' => "e",
        'ё' => "e",
        'ж' => "zh",
        'з' => "z",
        'и' => "i",
        'й' => "i",
        'к' => "k",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' => "u",
        'ф' => "f",
        'х' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' => "sh",
        'щ' => "shch",
        'ъ' => "",
        'ы' => "y",
        'ь' => "",
        'э' => "e",
        'ю' => "yu",
        'я' => "ya",
        _ => return None,
    })
}

/// Cyrillic -> Latin, character by character. Non-Cyrillic characters pass
/// through unchanged so mixed RU/EN names transliterate only the RU part.
pub fn transliterate(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match translit_char(ch) {
            Some(mapped) => out.push_str(mapped),
            None => out.push(ch),
        }
    }
    out
}

/// Stable conflict-match slug from a display name (ascii-ish, lowercase).
pub fn slugify(name: &str) -> String {
    let s = name.trim().to_lowercase();
    let s = transliterate(&s);
    let mut out = String::new();
    let mut pending_sep = false;
    for c in s.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending_sep && !out.is_empty() {
                out.push('_');
            }
            pending_sep = false;
            out.push(c);
        } else {
            pending_sep = true;
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "supplement".to_string()
    } else {
        out
    }
}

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

/// Coarse AM/PM/MEAL/DAY timing slot from a free-text `timing` value (RU/EN),
/// or `None` when blank or unmatched.
pub fn parse_slot(timing: Option<&str>) -> Option<&'static str> {
    let timing = timing?;
    if timing.is_empty() {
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

const DISPLAY_BUCKET_KEYWORDS: &[(&str, &[&str])] = &[
    ("утро", &["утро", "morning"]),
    ("день", &["день", "днем", "day", "afternoon", "midday"]),
    ("вечер", &["вечер", "evening"]),
    ("ночь", &["ночь", "night", "bedtime", "перед сном"]),
];

/// Canonical display bucket ('утро'/'день'/'вечер'/'ночь') for a free-text
/// `timing` value, or `None` when unmatched ("Other").
pub fn timing_bucket(timing: Option<&str>) -> Option<&'static str> {
    let timing = timing?;
    if timing.is_empty() {
        return None;
    }
    let text = timing.trim().to_lowercase().replace('ё', "е");
    for (bucket, keywords) in DISPLAY_BUCKET_KEYWORDS {
        if keywords.iter().any(|kw| text.contains(kw)) {
            return Some(bucket);
        }
    }
    None
}

/// The entity ref conflict alerts about this supplement are bound to.
pub fn supplement_ref(key: &str) -> String {
    format!("supplement:{key}")
}

fn proposed(
    key: &str,
    active: bool,
    timing_slot: Option<&str>,
    supplement_id: Option<i64>,
) -> Value {
    json!({
        "id": supplement_id,
        "key": key,
        "active": active,
        "timing_slot": timing_slot,
        "ref": supplement_ref(key),
    })
}

// ── Start/stop history ───────────────────────────────────────────────────────

async fn latest_period(
    conn: &mut Conn,
    supplement_id: i64,
) -> CoreResult<Option<SupplementPeriod>> {
    let row = conn
        .query_one(
            "SELECT * FROM supplement_periods WHERE supplement_id = ? \
             ORDER BY date DESC, id DESC LIMIT 1",
            params![supplement_id],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(period_from_row(&r)?)),
        None => Ok(None),
    }
}

/// Open or close the supplement's current period to match `active`.
/// Idempotent; switching off and back on the same day reopens that period.
pub async fn record_switch(
    conn: &mut Conn,
    row: &Supplement,
    active: bool,
    source: &str,
    on_date: Option<Date>,
) -> CoreResult<()> {
    let on_date = on_date.unwrap_or_else(today_local);
    let now = db_now();
    let latest = latest_period(conn, row.id).await?;
    if active {
        if let Some(latest) = &latest {
            if latest.end_date.is_none() {
                return Ok(());
            }
            if latest.end_date == Some(on_date) {
                conn.execute(
                    "UPDATE supplement_periods SET end_date = NULL, updated_at = ? WHERE id = ?",
                    params![now, latest.id],
                )
                .await?;
                return Ok(());
            }
        }
        conn.insert(
            "INSERT INTO supplement_periods \
             (supplement_id, end_date, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                row.id.into(),
                SqlVal::NullDate,
                on_date.into(),
                DOMAIN.into(),
                source.into(),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    } else if let Some(latest) = &latest {
        if latest.end_date.is_none() {
            let end_date = if on_date > latest.date {
                on_date
            } else {
                latest.date
            };
            conn.execute(
                "UPDATE supplement_periods SET end_date = ?, updated_at = ? WHERE id = ?",
                params![end_date, now, latest.id],
            )
            .await?;
        }
    }
    Ok(())
}

/// Every period, oldest first, keyed by supplement id.
pub async fn periods_by_supplement(
    conn: &mut Conn,
    supplement_ids: Option<&[i64]>,
) -> CoreResult<HashMap<i64, Vec<SupplementPeriod>>> {
    let sql = match supplement_ids {
        Some(ids) => {
            if ids.is_empty() {
                return Ok(HashMap::new());
            }
            let placeholders = vec!["?"; ids.len()].join(", ");
            format!(
                "SELECT * FROM supplement_periods WHERE supplement_id IN ({placeholders}) \
                 ORDER BY date, id"
            )
        }
        None => "SELECT * FROM supplement_periods ORDER BY date, id".to_string(),
    };
    let bind: Vec<SqlVal> = match supplement_ids {
        Some(ids) => ids.iter().map(|id| SqlVal::from(*id)).collect(),
        None => vec![],
    };
    let rows = conn.query_all(&sql, bind).await?;
    let mut out: HashMap<i64, Vec<SupplementPeriod>> = HashMap::new();
    for row in rows {
        let period = period_from_row(&row)?;
        out.entry(period.supplement_id).or_default().push(period);
    }
    Ok(out)
}

/// Start of the open period (taken since), or `None` when not being taken.
pub fn current_since(periods: &[SupplementPeriod]) -> Option<Date> {
    periods
        .last()
        .filter(|p| p.end_date.is_none())
        .map(|p| p.date)
}

/// When the last period ended, or `None` when one is still open or none exist.
pub fn last_stopped(periods: &[SupplementPeriod]) -> Option<Date> {
    periods.last().and_then(|p| p.end_date)
}

/// Compact history for a model or an export: `start`, `end` when stopped,
/// `inferred` when the start was reconstructed rather than recorded.
pub fn periods_view(periods: &[SupplementPeriod]) -> Vec<Value> {
    periods
        .iter()
        .map(|p| {
            let mut item = serde_json::Map::new();
            item.insert("start".to_string(), Value::String(p.date.to_string()));
            if let Some(end) = p.end_date {
                item.insert("end".to_string(), Value::String(end.to_string()));
            }
            if p.source == "inferred" {
                item.insert("inferred".to_string(), Value::Bool(true));
            }
            Value::Object(item)
        })
        .collect()
}

/// Start and stop events inside `[start, end]`, oldest first.
pub async fn switch_events(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<SwitchEvent>> {
    let supplements: HashMap<i64, Supplement> = list_supplements(conn, false)
        .await?
        .into_iter()
        .map(|s| (s.id, s))
        .collect();
    let within = |day: Date| -> bool {
        start.map(|s| day >= s).unwrap_or(true) && end.map(|e| day <= e).unwrap_or(true)
    };
    let mut events = Vec::new();
    let periods = periods_by_supplement(conn, None).await?;
    for (supplement_id, list) in periods {
        let Some(supp) = supplements.get(&supplement_id) else {
            continue;
        };
        for p in list {
            let inferred = p.source == "inferred";
            if within(p.date) {
                events.push(SwitchEvent {
                    date: p.date,
                    kind: "started".to_string(),
                    supplement_id: supp.id,
                    name: supp.name.clone(),
                    inferred,
                    period_id: p.id,
                });
            }
            if let Some(end_date) = p.end_date {
                if within(end_date) {
                    events.push(SwitchEvent {
                        date: end_date,
                        kind: "stopped".to_string(),
                        supplement_id: supp.id,
                        name: supp.name.clone(),
                        inferred: false,
                        period_id: p.id,
                    });
                }
            }
        }
    }
    events.sort_by(|a, b| (a.date, &a.name).cmp(&(b.date, &b.name)));
    Ok(events)
}

// ── CRUD ─────────────────────────────────────────────────────────────────────

/// Input for creating or updating a supplement (Python keyword arguments).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupplementInput {
    pub name: String,
    pub key: Option<String>,
    pub dose: Option<String>,
    pub timing: Option<String>,
    pub evidence: Option<String>,
    pub active: bool,
    pub contraindications: Option<String>,
    pub note: Option<String>,
    pub override_conflict: bool,
    pub source: String,
}

impl Default for SupplementInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            key: None,
            dose: None,
            timing: None,
            evidence: None,
            active: true,
            contraindications: None,
            note: None,
            override_conflict: false,
            source: "manual".to_string(),
        }
    }
}

impl SupplementInput {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }
}

pub async fn get_supplement(conn: &mut Conn, supplement_id: i64) -> CoreResult<Option<Supplement>> {
    let row = conn
        .query_one(
            "SELECT * FROM supplements WHERE id = ?",
            params![supplement_id],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(supplement_from_row(&r)?)),
        None => Ok(None),
    }
}

pub async fn list_supplements(conn: &mut Conn, active_only: bool) -> CoreResult<Vec<Supplement>> {
    let rows = if active_only {
        conn.query_all(
            "SELECT * FROM supplements WHERE active = ? ORDER BY active DESC, name",
            params![true],
        )
        .await?
    } else {
        conn.query_all(
            "SELECT * FROM supplements ORDER BY active DESC, name",
            vec![],
        )
        .await?
    };
    rows.iter().map(supplement_from_row).collect()
}

/// Look up a supplement by its ingredient key. Raises `Validation` when
/// multiple rows match the key.
pub async fn find_by_key(conn: &mut Conn, key: &str) -> CoreResult<Option<Supplement>> {
    let rows = conn
        .query_all(
            "SELECT * FROM supplements WHERE \"key\" = ? ORDER BY id",
            params![key],
        )
        .await?;
    if rows.len() > 1 {
        let mut matched = Vec::new();
        for r in &rows {
            let id = r.int("id").unwrap_or(0);
            let name = r.str("name").unwrap_or_default();
            let timing = match r.opt_str("timing") {
                Some(t) => t,
                None => "None".to_string(),
            };
            matched.push(format!("id={id} ('{name}', timing={timing})"));
        }
        return Err(CoreError::Validation(format!(
            "Ambiguous supplement key '{key}' matches multiple supplements: {}. Use supplement_id instead of key.",
            matched.join(", ")
        )));
    }
    match rows.first() {
        Some(r) => Ok(Some(supplement_from_row(r)?)),
        None => Ok(None),
    }
}

fn validate_evidence(evidence: Option<&str>) -> CoreResult<()> {
    if let Some(ev) = evidence {
        if !EVIDENCE_TIERS.contains(&ev) {
            return Err(CoreError::Validation(format!(
                "evidence must be one of A, B, C (got {ev:?})"
            )));
        }
    }
    Ok(())
}

fn resolve_key(input: &SupplementInput) -> String {
    match input.key.as_deref() {
        Some(k) if !k.is_empty() => k.to_string(),
        _ => conflict_catalog::normalize_ingredient(&input.name),
    }
}

pub async fn add_supplement(conn: &mut Conn, input: &SupplementInput) -> CoreResult<Supplement> {
    validate_evidence(input.evidence.as_deref())?;
    let resolved_key = resolve_key(input);
    let slot = parse_slot(input.timing.as_deref());
    conflict_engine::enforce(
        conn,
        DOMAIN,
        Some(proposed(&resolved_key, input.active, slot, None)),
        input.override_conflict,
        &supplement_ref(&resolved_key),
        false,
    )
    .await?;

    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO supplements \
             (domain, source, name, \"key\", dose, timing, evidence, active, contraindications, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                DOMAIN.into(),
                input.source.clone().into(),
                input.name.clone().into(),
                resolved_key.into(),
                input.dose.clone().into(),
                input.timing.clone().into(),
                input.evidence.clone().into(),
                input.active.into(),
                input.contraindications.clone().into(),
                input.note.clone().into(),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    let row = get_supplement(conn, id)
        .await?
        .ok_or_else(|| CoreError::Db("inserted supplement not found".to_string()))?;
    if input.active {
        record_switch(conn, &row, true, &input.source, None).await?;
    }
    conflict_engine::reconcile(conn, DOMAIN).await?;
    Ok(row)
}

pub async fn update_supplement(
    conn: &mut Conn,
    supplement_id: i64,
    input: &SupplementInput,
) -> CoreResult<Option<Supplement>> {
    let Some(row) = get_supplement(conn, supplement_id).await? else {
        return Ok(None);
    };
    validate_evidence(input.evidence.as_deref())?;
    let resolved_key = resolve_key(input);
    let slot = parse_slot(input.timing.as_deref());
    conflict_engine::enforce(
        conn,
        DOMAIN,
        Some(proposed(
            &resolved_key,
            input.active,
            slot,
            Some(supplement_id),
        )),
        input.override_conflict,
        &supplement_ref(&resolved_key),
        false,
    )
    .await?;

    let switched = row.active != input.active;
    let now = db_now();
    conn.execute(
        "UPDATE supplements SET name = ?, \"key\" = ?, dose = ?, timing = ?, evidence = ?, \
         active = ?, contraindications = ?, note = ?, updated_at = ? WHERE id = ?",
        vec![
            input.name.clone().into(),
            resolved_key.into(),
            input.dose.clone().into(),
            input.timing.clone().into(),
            input.evidence.clone().into(),
            input.active.into(),
            input.contraindications.clone().into(),
            input.note.clone().into(),
            now.into(),
            supplement_id.into(),
        ],
    )
    .await?;
    let updated = get_supplement(conn, supplement_id)
        .await?
        .ok_or_else(|| CoreError::Db("updated supplement missing".to_string()))?;
    if switched {
        record_switch(conn, &updated, input.active, &input.source, None).await?;
    }
    conflict_engine::reconcile(conn, DOMAIN).await?;
    Ok(Some(updated))
}

/// Toggle a catalog row's active flag — runs the conflict check when activating.
pub async fn set_active(
    conn: &mut Conn,
    supplement_id: i64,
    active: bool,
    override_conflict: bool,
    source: &str,
) -> CoreResult<Option<Supplement>> {
    let Some(row) = get_supplement(conn, supplement_id).await? else {
        return Ok(None);
    };
    if active {
        let slot = parse_slot(row.timing.as_deref());
        conflict_engine::enforce(
            conn,
            DOMAIN,
            Some(proposed(&row.key, true, slot, Some(row.id))),
            override_conflict,
            &supplement_ref(&row.key),
            false,
        )
        .await?;
    }
    let switched = row.active != active;
    let now = db_now();
    conn.execute(
        "UPDATE supplements SET active = ?, updated_at = ? WHERE id = ?",
        params![active, now, supplement_id],
    )
    .await?;
    let updated = get_supplement(conn, supplement_id)
        .await?
        .ok_or_else(|| CoreError::Db("updated supplement missing".to_string()))?;
    if switched {
        record_switch(conn, &updated, active, source, None).await?;
    }
    conflict_engine::reconcile(conn, DOMAIN).await?;
    Ok(Some(updated))
}

/// Take a supplement out of the catalog: `"deleted"`, `"archived"` or None.
/// One that was ever taken is switched off instead of deleted.
pub async fn remove_supplement(conn: &mut Conn, supplement_id: i64) -> CoreResult<Option<String>> {
    if get_supplement(conn, supplement_id).await?.is_none() {
        return Ok(None);
    }
    let taken = conn
        .query_scalar_i64(
            "SELECT COUNT(*) AS v FROM supplement_periods WHERE supplement_id = ?",
            params![supplement_id],
        )
        .await?
        .unwrap_or(0);
    if taken > 0 {
        set_active(conn, supplement_id, false, false, "manual").await?;
        return Ok(Some("archived".to_string()));
    }
    delete_supplement_checked(conn, supplement_id).await?;
    Ok(Some("deleted".to_string()))
}

async fn delete_supplement_checked(conn: &mut Conn, supplement_id: i64) -> CoreResult<bool> {
    let Some(_row) = get_supplement(conn, supplement_id).await? else {
        return Ok(false);
    };
    conn.execute(
        "DELETE FROM supplement_periods WHERE supplement_id = ?",
        params![supplement_id],
    )
    .await?;
    conn.execute(
        "DELETE FROM supplements WHERE id = ?",
        params![supplement_id],
    )
    .await?;
    conflict_engine::reconcile(conn, DOMAIN).await?;
    Ok(true)
}

/// Delete-or-archive (see [`remove_supplement`]); `true` when the id existed.
pub async fn delete_supplement(conn: &mut Conn, supplement_id: i64) -> CoreResult<bool> {
    Ok(remove_supplement(conn, supplement_id).await?.is_some())
}

/// Conflict-engine resolver: the catalog as match items (key + active flag +
/// parsed timing slot). Includes inactive rows because their `active` flag is
/// what rules match against.
pub async fn resolve_active(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let rows = conn
        .query_all("SELECT * FROM supplements ORDER BY id", vec![])
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let s = supplement_from_row(&row)?;
        out.push(json!({
            "id": s.id,
            "ref": supplement_ref(&s.key),
            "key": s.key,
            "active": s.active,
            "name": s.name,
            "timing_slot": parse_slot(s.timing.as_deref()),
        }));
    }
    Ok(out)
}

/// [`DomainResolver`] adapter for the conflict engine.
pub struct SupplementsResolver;

#[async_trait]
impl DomainResolver for SupplementsResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        resolve_active(conn).await
    }
}

/// Register the supplements resolver with the core conflict engine.
pub fn register_resolver() {
    conflict_engine::register_domain_resolver(DOMAIN, std::sync::Arc::new(SupplementsResolver));
}

// ── Full view collection for API / UI ─────────────────────────────────────────

pub fn item(s: &Supplement, periods: &[SupplementPeriod]) -> Value {
    json!({
        "id": s.id,
        "name": s.name,
        "key": s.key,
        "dose": s.dose,
        "timing": s.timing,
        "timing_slot": parse_slot(s.timing.as_deref()),
        "timing_bucket": timing_bucket(s.timing.as_deref()),
        "evidence": s.evidence,
        "active": s.active,
        "contraindications": s.contraindications,
        "contra": s.contraindications,
        "note": s.note,
        "since": current_since(periods).map(|d| d.to_string()),
        "stopped_on": last_stopped(periods).map(|d| d.to_string()),
    })
}

/// One catalog row as the dashboard shows it.
pub async fn item_view(conn: &mut Conn, row: &Supplement) -> CoreResult<Value> {
    let history = periods_by_supplement(conn, Some(&[row.id])).await?;
    let periods = history.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
    Ok(item(row, periods))
}

/// Collect everything needed by the Supplements dashboard in one round-trip.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    let all_supps = list_supplements(conn, false).await?;
    let active_alerts = vitals_core::alerts_service::list_active(conn, Some(DOMAIN)).await?;
    let history = periods_by_supplement(conn, None).await?;

    let mut active_items: Vec<Value> = Vec::new();
    let mut archived_items: Vec<Value> = Vec::new();
    for s in &all_supps {
        let periods = history.get(&s.id).map(Vec::as_slice).unwrap_or(&[]);
        let it = item(s, periods);
        if s.active {
            active_items.push(it);
        } else {
            archived_items.push(it);
        }
    }

    let bucket_of = |v: &Value| -> Option<String> {
        v.get("timing_bucket")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let morning_items: Vec<Value> = active_items
        .iter()
        .filter(|s| bucket_of(s).as_deref() == Some("утро"))
        .cloned()
        .collect();
    let day_items: Vec<Value> = active_items
        .iter()
        .filter(|s| bucket_of(s).as_deref() == Some("день"))
        .cloned()
        .collect();
    let evening_items: Vec<Value> = active_items
        .iter()
        .filter(|s| matches!(bucket_of(s).as_deref(), Some("вечер") | Some("ночь")))
        .cloned()
        .collect();
    let other_items: Vec<Value> = active_items
        .iter()
        .filter(|s| {
            !matches!(
                bucket_of(s).as_deref(),
                Some("утро") | Some("день") | Some("вечер") | Some("ночь")
            )
        })
        .cloned()
        .collect();

    let mut groups = vec![
        json!({
            "key": "morning",
            "label": t("app.supplements.timing.morning", &[]),
            "sub": t("app.supplements.timing_sub.morning", &[]),
            "tone": "cool",
            "items": morning_items,
        }),
        json!({
            "key": "day",
            "label": t("app.supplements.timing.day", &[]),
            "sub": t("app.supplements.timing_sub.day", &[]),
            "tone": "",
            "items": day_items,
        }),
        json!({
            "key": "evening",
            "label": t("app.supplements.timing.evening", &[]),
            "sub": t("app.supplements.timing_sub.evening", &[]),
            "tone": "violet",
            "items": evening_items,
        }),
    ];
    if !other_items.is_empty() {
        groups.push(json!({
            "key": "other",
            "label": t("app.supplements.timing.other", &[]),
            "sub": "",
            "tone": "",
            "items": other_items,
        }));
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

    Ok(json!({
        "groups": groups,
        "active": active_items,
        "active_count": active_items.len(),
        "total_count": all_supps.len(),
        "archived": archived_items,
        "alerts": alerts,
    }))
}
