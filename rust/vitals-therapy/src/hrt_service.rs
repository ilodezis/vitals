//! HRT / TRT domain service — compounds, doses, side effects, the
//! conflict-engine resolver and the dashboard collection.

use crate::hrt_cycle_service;
use crate::hrt_reminders;
use crate::hrt_template_service;
use crate::models::{HrtCompound, HrtDose, HrtSideEffect};
use crate::util::{py_format_g, py_repr_str};
use jiff::civil::Date;
use jiff::ToSpan;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, DOSE_UNITS, HRT_INJECTION_SITES};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::timeutils::{db_now, today_local};

/// A compound counts as part of the "current protocol" for conflict matching
/// if it was dosed within this trailing window.
pub const RECENT_WINDOW_DAYS: i64 = 21;

pub const HRT_SITE_MAP: &[(&str, &str)] = &[
    ("delt_l", "delt_left"),
    ("delt_r", "delt_right"),
    ("vg_l", "ventroglute_left"),
    ("vg_r", "ventroglute_right"),
    ("glute_l", "glute_left"),
    ("glute_r", "glute_right"),
    ("quad_l", "quad_left"),
    ("quad_r", "quad_right"),
];

const SITE_ORDER: &[&str] = &[
    "delt_left",
    "delt_right",
    "ventroglute_left",
    "ventroglute_right",
    "glute_left",
    "glute_right",
    "quad_left",
    "quad_right",
    "vastus_lateralis_left",
    "vastus_lateralis_right",
];

// ── Compounds (catalog) ─────────────────────────────────────────────────────

async fn components_for(
    conn: &mut Conn,
    compound_id: i64,
) -> CoreResult<Vec<crate::models::HrtCompoundComponent>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_compound_components WHERE compound_id = ? ORDER BY id ASC",
            vitals_core::params![compound_id],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(crate::models::hrt_component_from_row(row)?);
    }
    Ok(out)
}

async fn components_for_compounds(
    conn: &mut Conn,
    compound_ids: &[i64],
) -> CoreResult<HashMap<i64, Vec<crate::models::HrtCompoundComponent>>> {
    let mut map: HashMap<i64, Vec<crate::models::HrtCompoundComponent>> = HashMap::new();
    if compound_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = vec!["?"; compound_ids.len()].join(", ");
    let sql = format!(
        "SELECT * FROM hrt_compound_components WHERE compound_id IN ({placeholders}) ORDER BY id ASC"
    );
    let params: Vec<SqlVal> = compound_ids.iter().copied().map(SqlVal::Int).collect();
    let rows = conn.query_all(&sql, params).await?;
    for row in &rows {
        let comp = crate::models::hrt_component_from_row(row)?;
        map.entry(comp.compound_id).or_default().push(comp);
    }
    Ok(map)
}

pub async fn get_compound(conn: &mut Conn, key: &str) -> CoreResult<Option<HrtCompound>> {
    let row = conn
        .query_one(
            "SELECT * FROM hrt_compounds WHERE key = ?",
            vitals_core::params![key],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };
    let mut compound = crate::models::hrt_compound_from_row(&row)?;
    compound.components = components_for(conn, compound.id).await?;
    Ok(Some(compound))
}

pub async fn list_compounds(
    conn: &mut Conn,
    active_only: bool,
    compound_class: Option<&str>,
) -> CoreResult<Vec<HrtCompound>> {
    let mut sql = String::from("SELECT * FROM hrt_compounds");
    let mut params: Vec<SqlVal> = Vec::new();
    let mut clauses: Vec<&str> = Vec::new();
    if active_only {
        clauses.push("active = ?");
        params.push(SqlVal::Bool(true));
    }
    if compound_class.is_some() {
        clauses.push("compound_class = ?");
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    if let Some(class) = compound_class {
        params.push(SqlVal::from(class));
    }
    sql.push_str(" ORDER BY compound_class, name");
    let rows = conn.query_all(&sql, params).await?;
    let mut out = Vec::with_capacity(rows.len());
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let compound = crate::models::hrt_compound_from_row(row)?;
        ids.push(compound.id);
        out.push(compound);
    }
    let mut comps_map = components_for_compounds(conn, &ids).await?;
    for compound in &mut out {
        if let Some(components) = comps_map.remove(&compound.id) {
            compound.components = components;
        }
    }
    Ok(out)
}

pub async fn set_compound_active(
    conn: &mut Conn,
    compound_id: i64,
    active: bool,
) -> CoreResult<Option<HrtCompound>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM hrt_compounds WHERE id = ?",
            vitals_core::params![compound_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let key = row
        .str("key")
        .ok_or_else(|| CoreError::Db("hrt_compounds.key missing".to_string()))?;
    let now = db_now();
    conn.execute(
        "UPDATE hrt_compounds SET active = ?, updated_at = ? WHERE id = ?",
        vitals_core::params![active, now, compound_id],
    )
    .await?;
    get_compound(conn, &key).await
}

// ── Dose amount resolution ───────────────────────────────────────────────────

/// Work out the numeric dose and its unit. If `dose` is omitted but a volume
/// and a concentration are known, compute mg = ml × mg/ml.
pub fn resolve_amount(
    dose: Option<f64>,
    unit: Option<&str>,
    volume_ml: Option<f64>,
    concentration_mg_ml: Option<f64>,
    compound: Option<&HrtCompound>,
) -> CoreResult<(f64, String)> {
    let default_unit = compound
        .map(|c| c.dose_unit.clone())
        .unwrap_or_else(|| "mg".to_string());
    let raw_unit = unit
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| (!default_unit.is_empty()).then_some(default_unit))
        .unwrap_or_else(|| "mg".to_string());
    let mut unit_out = raw_unit.trim().to_lowercase();

    let mut dose_value = dose;
    if dose_value.is_none() {
        let conc = concentration_mg_ml.or_else(|| compound.and_then(|c| c.conc_mg_ml));
        if let (Some(volume), Some(conc)) = (volume_ml, conc) {
            if !volume.is_finite() || !conc.is_finite() || volume <= 0.0 || conc <= 0.0 {
                return Err(CoreError::Validation(
                    "volume_ml and concentration_mg_ml must be finite positive numbers".to_string(),
                ));
            }
            dose_value = Some(volume * conc);
            unit_out = "mg".to_string();
        } else {
            return Err(CoreError::Validation(
                "provide dose, or volume_ml together with a known concentration".to_string(),
            ));
        }
    }
    let Some(dose_value) = dose_value else {
        return Err(CoreError::Validation(
            "dose must be a positive number".to_string(),
        ));
    };
    if !dose_value.is_finite() || dose_value <= 0.0 {
        return Err(CoreError::Validation(
            "dose must be a positive number".to_string(),
        ));
    }
    if !DOSE_UNITS.contains(&unit_out.as_str()) {
        return Err(CoreError::Validation(format!(
            "unknown dose unit: {}",
            py_repr_str(&unit_out)
        )));
    }
    Ok((dose_value, unit_out))
}

fn clean_str(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn clean_site(site: Option<&str>) -> CoreResult<Option<String>> {
    let mut site_v = clean_str(site);
    if let Some(current) = site_v.as_deref() {
        if let Some((_, mapped)) = HRT_SITE_MAP.iter().find(|(short, _)| *short == current) {
            site_v = Some((*mapped).to_string());
        }
    }
    if let Some(current) = site_v.as_deref() {
        if !HRT_INJECTION_SITES.contains(&current) {
            return Err(CoreError::Validation(format!(
                "unknown injection site: {}",
                py_repr_str(site.unwrap_or(current))
            )));
        }
    }
    Ok(site_v)
}

// ── Doses ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct HrtDoseInput {
    pub compound_key: String,
    pub on_date: Date,
    pub dose: Option<f64>,
    pub unit: Option<String>,
    pub volume_ml: Option<f64>,
    pub concentration_mg_ml: Option<f64>,
    pub brand: Option<String>,
    pub lab: Option<String>,
    pub batch: Option<String>,
    pub site: Option<String>,
    pub note: Option<String>,
    pub override_: bool,
}

impl HrtDoseInput {
    pub fn new(compound_key: impl Into<String>, on_date: Date) -> Self {
        Self {
            compound_key: compound_key.into(),
            on_date,
            dose: None,
            unit: None,
            volume_ml: None,
            concentration_mg_ml: None,
            brand: None,
            lab: None,
            batch: None,
            site: None,
            note: None,
            override_: false,
        }
    }
}

/// Partial edit for [`update_dose_patch`]. Outer `None` keeps the stored value;
/// `Some(v)` replaces it (and `Some(None)` clears a nullable column).
#[derive(Debug, Clone, Default)]
pub struct HrtDosePatch {
    pub compound_key: Option<String>,
    pub on_date: Option<Date>,
    pub dose: Option<f64>,
    pub unit: Option<String>,
    pub volume_ml: Option<Option<f64>>,
    pub concentration_mg_ml: Option<Option<f64>>,
    pub brand: Option<Option<String>>,
    pub lab: Option<Option<String>>,
    pub batch: Option<Option<String>>,
    pub site: Option<Option<String>>,
    pub note: Option<Option<String>>,
    pub override_: bool,
}

/// Merge a partial edit onto the stored dose. A new `volume_ml` or
/// `concentration_mg_ml` without an explicit `dose` clears the stored dose so
/// the service recomputes mg from the new volume/concentration; an explicit
/// `dose` always wins.
pub fn merge_dose_patch(existing: &HrtDose, patch: &HrtDosePatch) -> HrtDoseInput {
    let compound_key = patch
        .compound_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| existing.compound_key.clone());
    let on_date = patch.on_date.unwrap_or(existing.date);
    let recompute = patch.dose.is_none()
        && (patch.volume_ml.as_ref().and_then(|v| *v).is_some()
            || patch
                .concentration_mg_ml
                .as_ref()
                .and_then(|v| *v)
                .is_some());
    let mut input = HrtDoseInput::new(compound_key, on_date);
    input.dose = if recompute {
        None
    } else {
        patch.dose.or(Some(existing.dose))
    };
    input.unit = patch
        .unit
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| Some(existing.unit.clone()));
    input.volume_ml = match &patch.volume_ml {
        Some(v) => *v,
        None => existing.volume_ml,
    };
    input.concentration_mg_ml = match &patch.concentration_mg_ml {
        Some(v) => *v,
        None => existing.concentration_mg_ml,
    };
    input.brand = match &patch.brand {
        Some(v) => v.clone(),
        None => existing.brand.clone(),
    };
    input.lab = match &patch.lab {
        Some(v) => v.clone(),
        None => existing.lab.clone(),
    };
    input.batch = match &patch.batch {
        Some(v) => v.clone(),
        None => existing.batch.clone(),
    };
    input.site = match &patch.site {
        Some(v) => v.clone(),
        None => existing.site.clone(),
    };
    input.note = match &patch.note {
        Some(v) => v.clone(),
        None => existing.note.clone(),
    };
    input.override_ = patch.override_;
    input
}

/// Apply a partial edit to a stored dose (shared by REST PATCH and MCP
/// `save_hrt`). Returns `None` when the dose does not exist.
pub async fn update_dose_patch(
    conn: &mut Conn,
    dose_id: i64,
    patch: &HrtDosePatch,
) -> CoreResult<Option<HrtDose>> {
    let Some(existing) = fetch_dose(conn, dose_id).await? else {
        return Ok(None);
    };
    let input = merge_dose_patch(&existing, patch);
    update_dose(conn, dose_id, &input).await
}

fn dose_from_row(row: &vitals_core::DbRow) -> CoreResult<HrtDose> {
    crate::models::hrt_dose_from_row(row)
}

async fn fetch_dose(conn: &mut Conn, dose_id: i64) -> CoreResult<Option<HrtDose>> {
    let row = conn
        .query_one(
            "SELECT * FROM hrt_doses WHERE id = ?",
            vitals_core::params![dose_id],
        )
        .await?;
    row.as_ref().map(dose_from_row).transpose()
}

pub async fn log_dose(conn: &mut Conn, input: &HrtDoseInput) -> CoreResult<HrtDose> {
    let key = input.compound_key.trim();
    if key.is_empty() {
        return Err(CoreError::Validation(
            "compound_key is required".to_string(),
        ));
    }
    let compound = get_compound(conn, key).await?;
    let (dose_v, unit_v) = resolve_amount(
        input.dose,
        input.unit.as_deref(),
        input.volume_ml,
        input.concentration_mg_ml,
        compound.as_ref(),
    )?;
    let site_v = clean_site(input.site.as_deref())?;

    conflict_engine::enforce(
        conn,
        Domain::Hrt.as_str(),
        Some(json!({
            "compound_key": key,
            "compound_class": compound.as_ref().map(|c| c.compound_class.clone()),
        })),
        input.override_,
        &format!("dose:{}:{}", input.on_date, key),
        false,
    )
    .await?;

    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO hrt_doses (date, domain, source, compound_id, compound_key, dose, \
             unit, volume_ml, concentration_mg_ml, brand, lab, batch, site, note, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Date(input.on_date),
                SqlVal::from("hrt"),
                SqlVal::from("manual"),
                SqlVal::int_opt(compound.as_ref().map(|c| c.id)),
                SqlVal::from(key),
                SqlVal::Float(dose_v),
                SqlVal::from(unit_v.as_str()),
                SqlVal::float_opt(input.volume_ml),
                SqlVal::float_opt(input.concentration_mg_ml),
                SqlVal::text_opt(clean_str(input.brand.as_deref())),
                SqlVal::text_opt(clean_str(input.lab.as_deref())),
                SqlVal::text_opt(clean_str(input.batch.as_deref())),
                SqlVal::text_opt(site_v),
                SqlVal::text_opt(input.note.clone()),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    fetch_dose(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("inserted HRT dose not found".to_string()))
}

pub async fn update_dose(
    conn: &mut Conn,
    dose_id: i64,
    input: &HrtDoseInput,
) -> CoreResult<Option<HrtDose>> {
    if fetch_dose(conn, dose_id).await?.is_none() {
        return Ok(None);
    }
    let key = input.compound_key.trim();
    if key.is_empty() {
        return Err(CoreError::Validation(
            "compound_key is required".to_string(),
        ));
    }
    let compound = get_compound(conn, key).await?;
    let (dose_v, unit_v) = resolve_amount(
        input.dose,
        input.unit.as_deref(),
        input.volume_ml,
        input.concentration_mg_ml,
        compound.as_ref(),
    )?;
    let site_v = clean_site(input.site.as_deref())?;

    conflict_engine::enforce(
        conn,
        Domain::Hrt.as_str(),
        Some(json!({
            "compound_key": key,
            "compound_class": compound.as_ref().map(|c| c.compound_class.clone()),
        })),
        input.override_,
        &format!("dose:{}:{}", input.on_date, key),
        false,
    )
    .await?;

    let now = db_now();
    conn.execute(
        "UPDATE hrt_doses SET date = ?, compound_id = ?, compound_key = ?, dose = ?, \
         unit = ?, volume_ml = ?, concentration_mg_ml = ?, brand = ?, lab = ?, batch = ?, \
         site = ?, note = ?, updated_at = ? WHERE id = ?",
        vec![
            SqlVal::Date(input.on_date),
            SqlVal::int_opt(compound.as_ref().map(|c| c.id)),
            SqlVal::from(key),
            SqlVal::Float(dose_v),
            SqlVal::from(unit_v.as_str()),
            SqlVal::float_opt(input.volume_ml),
            SqlVal::float_opt(input.concentration_mg_ml),
            SqlVal::text_opt(clean_str(input.brand.as_deref())),
            SqlVal::text_opt(clean_str(input.lab.as_deref())),
            SqlVal::text_opt(clean_str(input.batch.as_deref())),
            SqlVal::text_opt(site_v),
            SqlVal::text_opt(input.note.clone()),
            SqlVal::DateTime(now),
            SqlVal::Int(dose_id),
        ],
    )
    .await?;
    fetch_dose(conn, dose_id).await
}

pub async fn list_doses(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    limit: Option<i64>,
) -> CoreResult<Vec<HrtDose>> {
    let mut sql = String::from("SELECT * FROM hrt_doses");
    let mut params: Vec<SqlVal> = Vec::new();
    let mut clauses: Vec<&str> = Vec::new();
    if start.is_some() {
        clauses.push("date >= ?");
    }
    if end.is_some() {
        clauses.push("date <= ?");
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    if let Some(start) = start {
        params.push(SqlVal::Date(start));
    }
    if let Some(end) = end {
        params.push(SqlVal::Date(end));
    }
    sql.push_str(" ORDER BY date DESC, id DESC");
    if let Some(limit) = limit {
        sql.push_str(" LIMIT ?");
        params.push(SqlVal::Int(limit));
    }
    let rows = conn.query_all(&sql, params).await?;
    rows.iter().map(dose_from_row).collect()
}

pub async fn last_dose(conn: &mut Conn) -> CoreResult<Option<HrtDose>> {
    let row = conn
        .query_one(
            "SELECT * FROM hrt_doses ORDER BY date DESC, id DESC LIMIT 1",
            vec![],
        )
        .await?;
    row.as_ref().map(dose_from_row).transpose()
}

/// How many times each body-map site has been used.
pub fn site_frequency(doses: &[HrtDose]) -> BTreeMap<String, i64> {
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for dose in doses {
        if let Some(site) = dose.site.as_deref().filter(|s| !s.is_empty()) {
            *counts.entry(site.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

pub async fn delete_dose(conn: &mut Conn, dose_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM hrt_doses WHERE id = ?",
            vitals_core::params![dose_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Side effects ─────────────────────────────────────────────────────────────

pub async fn log_side_effect(
    conn: &mut Conn,
    on_date: Date,
    effect_type: &str,
    severity: i64,
    note: Option<&str>,
) -> CoreResult<HrtSideEffect> {
    let clean_type = effect_type.trim();
    if clean_type.is_empty() {
        return Err(CoreError::Validation("effect_type is required".to_string()));
    }
    if !(1..=5).contains(&severity) {
        return Err(CoreError::Validation(
            "severity must be between 1 and 5".to_string(),
        ));
    }
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO hrt_side_effects (date, domain, source, effect_type, severity, note, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Date(on_date),
                SqlVal::from("hrt"),
                SqlVal::from("manual"),
                SqlVal::from(clean_type),
                SqlVal::Int(severity),
                SqlVal::text_opt(note.map(|s| s.to_string())),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    let row = conn
        .query_one(
            "SELECT * FROM hrt_side_effects WHERE id = ?",
            vitals_core::params![id],
        )
        .await?
        .ok_or_else(|| CoreError::Internal("inserted side effect not found".to_string()))?;
    crate::models::hrt_side_effect_from_row(&row)
}

pub async fn list_side_effects(conn: &mut Conn) -> CoreResult<Vec<HrtSideEffect>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_side_effects ORDER BY date DESC, id DESC",
            vec![],
        )
        .await?;
    rows.iter()
        .map(crate::models::hrt_side_effect_from_row)
        .collect()
}

pub async fn delete_side_effect(conn: &mut Conn, effect_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM hrt_side_effects WHERE id = ?",
            vitals_core::params![effect_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Conflict-engine resolver ─────────────────────────────────────────────────

pub async fn resolve_active(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let today = today_local();
    let cutoff = today - RECENT_WINDOW_DAYS.days();
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();

    let add = |key: &str,
               compound_class: Option<String>,
               route: Option<String>,
               aromatizes: Option<String>,
               seen: &mut Vec<String>,
               out: &mut Vec<Value>| {
        if key.is_empty() || seen.iter().any(|k| k == key) {
            return;
        }
        seen.push(key.to_string());
        out.push(json!({
            "compound_key": key,
            "compound_class": compound_class,
            "route": route,
            "aromatizes": aromatizes,
            "active": true,
        }));
    };

    let dose_rows = conn
        .query_all(
            "SELECT hrt_doses.compound_key AS compound_key, \
             hrt_compounds.compound_class AS compound_class, \
             hrt_compounds.route AS route, hrt_compounds.aromatizes AS aromatizes \
             FROM hrt_doses LEFT JOIN hrt_compounds \
             ON hrt_doses.compound_id = hrt_compounds.id \
             WHERE hrt_doses.date >= ? ORDER BY hrt_doses.id ASC",
            vitals_core::params![cutoff],
        )
        .await?;
    for row in &dose_rows {
        let Some(key) = row.str("compound_key") else {
            continue;
        };
        add(
            &key,
            row.opt_str("compound_class"),
            row.opt_str("route"),
            row.opt_str("aromatizes"),
            &mut seen,
            &mut out,
        );
    }

    let cycle_row = conn
        .query_one(
            "SELECT id FROM hrt_cycles \
             WHERE domain = ? AND start_date <= ? AND (end_date IS NULL OR end_date >= ?) \
             ORDER BY start_date DESC, id DESC LIMIT 1",
            vitals_core::params!["hrt", today, today],
        )
        .await?;
    if let Some(cycle_row) = cycle_row {
        if let Some(cycle_id) = cycle_row.int("id") {
            let item_rows = conn
                .query_all(
                    "SELECT ci.compound_key AS compound_key, \
                     c.compound_class AS compound_class, c.route AS route, \
                     c.aromatizes AS aromatizes \
                     FROM hrt_cycle_items ci LEFT JOIN hrt_compounds c \
                     ON ci.compound_id = c.id \
                     WHERE ci.cycle_id = ? ORDER BY ci.id ASC",
                    vitals_core::params![cycle_id],
                )
                .await?;
            for item_row in &item_rows {
                let Some(key) = item_row.str("compound_key") else {
                    continue;
                };
                add(
                    &key,
                    item_row.opt_str("compound_class"),
                    item_row.opt_str("route"),
                    item_row.opt_str("aromatizes"),
                    &mut seen,
                    &mut out,
                );
            }
        }
    }
    Ok(out)
}

pub struct HrtResolver;

#[async_trait::async_trait]
impl conflict_engine::DomainResolver for HrtResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        resolve_active(conn).await
    }
}

// ── Full view collection for API / UI ───────────────────────────────────────

pub fn site_labels() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for site in SITE_ORDER {
        out.insert(
            (*site).to_string(),
            i18n::t(&format!("app.hrt.site.{site}"), &[]),
        );
    }
    out
}

/// A compound's name in the current language.
pub fn compound_label(compound: &HrtCompound) -> String {
    let name_ru = compound.name_ru.as_deref().unwrap_or("");
    if i18n::current_lang() == "ru" {
        pick_nonempty(&[name_ru, compound.name.as_str()])
            .or_else(|| Some(compound.name.clone()))
            .unwrap_or_default()
    } else {
        pick_nonempty(&[compound.name.as_str(), name_ru])
            .or_else(|| Some(compound.name.clone()))
            .unwrap_or_default()
    }
}

fn pick_nonempty(values: &[&str]) -> Option<String> {
    values
        .iter()
        .find(|s| !s.is_empty())
        .map(|s| (*s).to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CycleProgress {
    pub week: i64,
    pub weeks: Option<i64>,
    pub pct: Option<i64>,
}

pub fn cycle_progress_data(
    cycle: Option<&crate::models::HrtCycle>,
    today: Date,
) -> Option<CycleProgress> {
    let cycle = cycle?;
    if cycle.end_date.is_none() {
        let elapsed = std::cmp::max((today - cycle.start_date).get_days() as i64, 0);
        return Some(CycleProgress {
            week: elapsed / 7 + 1,
            weeks: None,
            pct: None,
        });
    }
    let end = cycle.end_date?;
    let total = (end - cycle.start_date).get_days() as i64 + 1;
    if total <= 0 {
        return None;
    }
    let elapsed = std::cmp::min(
        std::cmp::max((today - cycle.start_date).get_days() as i64 + 1, 0),
        total,
    );
    let week = if elapsed > 0 {
        (elapsed - 1) / 7 + 1
    } else {
        0
    };
    let pct = (elapsed as f64 * 100.0 / total as f64).round_ties_even() as i64;
    Some(CycleProgress {
        week,
        weeks: Some((total - 1) / 7 + 1),
        pct: Some(pct),
    })
}

fn first_segment(schedule: &Value) -> Option<&Map<String, Value>> {
    schedule.as_array()?.first()?.as_object()
}

fn schedule_dose_value(schedule: &Value) -> Value {
    first_segment(schedule)
        .and_then(|seg| seg.get("dose").cloned())
        .unwrap_or_else(|| json!(0.0))
}

fn schedule_value(schedule: &Value, key: &str) -> Value {
    first_segment(schedule)
        .and_then(|seg| seg.get(key).cloned())
        .unwrap_or(Value::Null)
}

pub async fn collect(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<Value> {
    let today = on_date.unwrap_or_else(today_local);
    hrt_reminders::refresh_all(conn, None).await?;

    let all_compounds = list_compounds(conn, false, None).await?;
    let compounds: Vec<&HrtCompound> = all_compounds.iter().filter(|c| c.active).collect();
    let compound_names: BTreeMap<String, String> = all_compounds
        .iter()
        .map(|c| (c.key.clone(), compound_label(c)))
        .collect();

    let doses = list_doses(conn, None, None, Some(100)).await?;
    let last = last_dose(conn).await?;
    let side_effects = list_side_effects(conn).await?;
    let active_c = hrt_cycle_service::active_cycle(conn, Some(today)).await?;
    let all_templates = hrt_template_service::list_templates(conn).await?;

    let planned_admins = hrt_cycle_service::planned_administrations(
        conn,
        today,
        today + 21.days(),
        active_c.as_ref(),
    )
    .await?;
    let release_pts = hrt_cycle_service::release_series(
        conn,
        today - 30.days(),
        today + 60.days(),
        1,
        true,
        active_c.as_ref(),
    )
    .await?;

    let active_cycle_dict = if let Some(active) = &active_c {
        let prog = cycle_progress_data(Some(active), today);
        let cadence = hrt_reminders::panel_window(&active.kind);
        let mut items_list = Vec::with_capacity(active.items.len());
        for it in &active.items {
            let dose_value = schedule_dose_value(&it.schedule);
            let every = schedule_value(&it.schedule, "interval_days");
            let duration_days = schedule_value(&it.schedule, "duration_days");
            let flat = it
                .schedule
                .as_array()
                .map(|arr| {
                    arr.len() == 1
                        && arr
                            .first()
                            .and_then(|v| v.as_object())
                            .and_then(|seg| seg.get("dose"))
                            .is_some_and(|v| !v.is_null())
                })
                .unwrap_or(false);
            let from = if it.start_offset_days != 0 {
                it.start_offset_days / 7 + 1
            } else {
                1
            };
            items_list.push(json!({
                "id": it.id,
                "compoundKey": it.compound_key,
                "name": compound_names.get(&it.compound_key).cloned().unwrap_or_else(|| it.compound_key.clone()),
                "dose": dose_value,
                "unit": it.unit,
                "every": every,
                "from": from,
                "durationDays": duration_days,
                "flat": flat,
                "note": it.note,
            }));
        }
        Some(json!({
            "id": active.id,
            "kind": active.kind,
            "name": active.name.clone().unwrap_or_default(),
            "start": active.start_date.to_string(),
            "end": active.end_date.map(|d| d.to_string()),
            "note": active.note,
            "cadence": cadence,
            "week": prog.as_ref().map(|p| p.week),
            "weeks": prog.as_ref().and_then(|p| p.weeks),
            "pct": prog.as_ref().and_then(|p| p.pct),
            "items": items_list,
        }))
    } else {
        None
    };

    let mut doses_list = Vec::with_capacity(doses.len());
    for d in &doses {
        doses_list.push(json!({
            "id": d.id,
            "date": d.date.to_string(),
            "name": compound_names.get(&d.compound_key).cloned().unwrap_or_else(|| d.compound_key.clone()),
            "compoundKey": d.compound_key,
            "dose": format!("{} {}", py_format_g(d.dose), d.unit),
            "doseVal": d.dose,
            "unit": d.unit,
            "ml": d.volume_ml,
            "concMgMl": d.concentration_mg_ml,
            "brand": d.brand,
            "lab": d.lab,
            "batch": d.batch,
            "site": d.site,
            "note": d.note,
        }));
    }

    let mut side_list = Vec::with_capacity(side_effects.len());
    for se in &side_effects {
        side_list.push(json!({
            "id": se.id,
            "date": se.date.to_string(),
            "name": se.effect_type,
            "sev": se.severity,
            "note": se.note,
        }));
    }

    let mut tpl_list = Vec::with_capacity(all_templates.len());
    for t in &all_templates {
        let mut tpl_items = Vec::with_capacity(t.items.len());
        for it in &t.items {
            let comp_name = compound_names
                .get(&it.compound_key)
                .cloned()
                .unwrap_or_else(|| it.compound_key.clone());
            let start_week = it.start_offset_days / 7;
            tpl_items.push(json!([comp_name, start_week]));
        }
        tpl_list.push(json!({
            "id": t.id,
            "name": t.name,
            "kind": t.kind,
            "items": tpl_items,
            "exportJson": hrt_template_service::export_template_json(t),
        }));
    }

    let mut planned_list = Vec::new();
    for pa in planned_admins.iter().take(12) {
        let date = pa.get("date").and_then(|v| v.as_str()).unwrap_or("");
        let comp_k = pa
            .get("compound_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let dose_val = pa.get("dose").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let unit_val = pa
            .get("unit")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("mg");
        planned_list.push(json!({
            "date": date,
            "name": compound_names.get(comp_k).cloned().unwrap_or_else(|| comp_k.to_string()),
            "compoundKey": comp_k,
            "dose": format!("{} {}", py_format_g(dose_val), unit_val),
            "doseVal": dose_val,
            "unit": unit_val,
        }));
    }

    let site_counts: Map<String, Value> = site_frequency(&doses)
        .into_iter()
        .map(|(k, v)| (k, json!(v)))
        .collect();

    let last_dict = last.as_ref().map(|d| {
        json!({
            "date": d.date.to_string(),
            "name": compound_names.get(&d.compound_key).cloned().unwrap_or_else(|| d.compound_key.clone()),
            "dose": format!("{} {}", py_format_g(d.dose), d.unit),
        })
    });

    let site_labels_map: Map<String, Value> = site_labels()
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();

    let mut compounds_json = Vec::with_capacity(compounds.len());
    for c in &compounds {
        compounds_json.push(json!({
            "id": c.id,
            "key": c.key,
            "name": compound_label(c),
            "compoundClass": c.compound_class,
            "ester": c.ester,
            "route": c.route,
            "doseUnit": c.dose_unit,
            "concMgMl": c.conc_mg_ml,
        }));
    }

    Ok(json!({
        "cycle": active_cycle_dict,
        "doses": doses_list,
        "sideEffects": side_list,
        "templates": tpl_list,
        "planned": planned_list,
        "release": release_pts,
        "catalog": compounds.len() as i64,
        "compounds": compounds_json,
        "siteLabels": Value::Object(site_labels_map),
        "siteCounts": Value::Object(site_counts),
        "last": last_dict,
    }))
}
