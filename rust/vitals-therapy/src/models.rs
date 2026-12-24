//! Row structs for the GLP-1 and HRT domains, decoded from dynamic `DbRow`
//! maps.

use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vitals_core::db::{DbRow, DbRowHelpers};
use vitals_core::errors::{CoreError, CoreResult};

fn req_str(row: &DbRow, table: &str, col: &str) -> CoreResult<String> {
    row.str(col)
        .ok_or_else(|| CoreError::Db(format!("{table}.{col} missing")))
}

fn req_date(row: &DbRow, table: &str, col: &str) -> CoreResult<Date> {
    row.date(col)
        .ok_or_else(|| CoreError::Db(format!("{table}.{col} missing")))
}

fn req_int(row: &DbRow, table: &str, col: &str) -> CoreResult<i64> {
    row.int(col)
        .ok_or_else(|| CoreError::Db(format!("{table}.{col} missing")))
}

fn req_float(row: &DbRow, table: &str, col: &str) -> CoreResult<f64> {
    row.float(col)
        .ok_or_else(|| CoreError::Db(format!("{table}.{col} missing")))
}

// ── GLP-1 ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Injection {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub drug: String,
    pub dose_mg: f64,
    pub site: Option<String>,
    pub site_x: Option<f64>,
    pub site_y: Option<f64>,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn injection_from_row(row: &DbRow) -> CoreResult<Injection> {
    Ok(Injection {
        id: req_int(row, "glp1_injections", "id")?,
        date: req_date(row, "glp1_injections", "date")?,
        domain: row.str("domain").unwrap_or_else(|| "glp1".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        drug: req_str(row, "glp1_injections", "drug")?,
        dose_mg: req_float(row, "glp1_injections", "dose_mg")?,
        site: row.opt_str("site"),
        site_x: row.opt_float("site_x"),
        site_y: row.opt_float("site_y"),
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DosePhase {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub start_date: Date,
    pub end_date: Option<Date>,
    pub drug: String,
    pub dose_mg: f64,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn dose_phase_from_row(row: &DbRow) -> CoreResult<DosePhase> {
    Ok(DosePhase {
        id: req_int(row, "glp1_dose_phases", "id")?,
        domain: row.str("domain").unwrap_or_else(|| "glp1".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        start_date: req_date(row, "glp1_dose_phases", "start_date")?,
        end_date: row.opt_date("end_date"),
        drug: req_str(row, "glp1_dose_phases", "drug")?,
        dose_mg: req_float(row, "glp1_dose_phases", "dose_mg")?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Glp1SideEffect {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub effect_type: String,
    pub severity: i64,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn glp1_side_effect_from_row(row: &DbRow) -> CoreResult<Glp1SideEffect> {
    Ok(Glp1SideEffect {
        id: req_int(row, "glp1_side_effects", "id")?,
        date: req_date(row, "glp1_side_effects", "date")?,
        domain: row.str("domain").unwrap_or_else(|| "glp1".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        effect_type: req_str(row, "glp1_side_effects", "effect_type")?,
        severity: req_int(row, "glp1_side_effects", "severity")?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

// ── HRT ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtCompoundComponent {
    pub id: i64,
    pub compound_id: i64,
    pub ester: String,
    pub mg: f64,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_component_from_row(row: &DbRow) -> CoreResult<HrtCompoundComponent> {
    Ok(HrtCompoundComponent {
        id: req_int(row, "hrt_compound_components", "id")?,
        compound_id: req_int(row, "hrt_compound_components", "compound_id")?,
        ester: req_str(row, "hrt_compound_components", "ester")?,
        mg: req_float(row, "hrt_compound_components", "mg")?,
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtCompound {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub key: String,
    pub name: String,
    pub name_ru: Option<String>,
    pub compound_class: String,
    pub ester: Option<String>,
    pub route: String,
    pub dose_unit: String,
    pub conc_mg_ml: Option<f64>,
    pub tablet_mg: Option<f64>,
    pub half_life_hours: Option<f64>,
    pub active_fraction: f64,
    pub aromatizes: Option<String>,
    pub aliases: Option<Value>,
    pub active: bool,
    pub note: Option<String>,
    pub components: Vec<HrtCompoundComponent>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_compound_from_row(row: &DbRow) -> CoreResult<HrtCompound> {
    Ok(HrtCompound {
        id: req_int(row, "hrt_compounds", "id")?,
        domain: row.str("domain").unwrap_or_else(|| "hrt".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        key: req_str(row, "hrt_compounds", "key")?,
        name: req_str(row, "hrt_compounds", "name")?,
        name_ru: row.opt_str("name_ru"),
        compound_class: req_str(row, "hrt_compounds", "compound_class")?,
        ester: row.opt_str("ester"),
        route: req_str(row, "hrt_compounds", "route")?,
        dose_unit: row
            .str("dose_unit")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mg".to_string()),
        conc_mg_ml: row.opt_float("conc_mg_ml"),
        tablet_mg: row.opt_float("tablet_mg"),
        half_life_hours: row.opt_float("half_life_hours"),
        active_fraction: row.opt_float("active_fraction").unwrap_or(1.0),
        aromatizes: row.opt_str("aromatizes"),
        aliases: row.opt_json("aliases"),
        active: row.opt_bool("active").unwrap_or(true),
        note: row.opt_str("note"),
        components: Vec::new(),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtDose {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub compound_id: Option<i64>,
    pub compound_key: String,
    pub dose: f64,
    pub unit: String,
    pub volume_ml: Option<f64>,
    pub concentration_mg_ml: Option<f64>,
    pub brand: Option<String>,
    pub lab: Option<String>,
    pub batch: Option<String>,
    pub site: Option<String>,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_dose_from_row(row: &DbRow) -> CoreResult<HrtDose> {
    Ok(HrtDose {
        id: req_int(row, "hrt_doses", "id")?,
        date: req_date(row, "hrt_doses", "date")?,
        domain: row.str("domain").unwrap_or_else(|| "hrt".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        compound_id: row.opt_int("compound_id"),
        compound_key: req_str(row, "hrt_doses", "compound_key")?,
        dose: req_float(row, "hrt_doses", "dose")?,
        unit: row
            .str("unit")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mg".to_string()),
        volume_ml: row.opt_float("volume_ml"),
        concentration_mg_ml: row.opt_float("concentration_mg_ml"),
        brand: row.opt_str("brand"),
        lab: row.opt_str("lab"),
        batch: row.opt_str("batch"),
        site: row.opt_str("site"),
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtSideEffect {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub effect_type: String,
    pub severity: i64,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_side_effect_from_row(row: &DbRow) -> CoreResult<HrtSideEffect> {
    Ok(HrtSideEffect {
        id: req_int(row, "hrt_side_effects", "id")?,
        date: req_date(row, "hrt_side_effects", "date")?,
        domain: row.str("domain").unwrap_or_else(|| "hrt".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        effect_type: req_str(row, "hrt_side_effects", "effect_type")?,
        severity: req_int(row, "hrt_side_effects", "severity")?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtCycleItem {
    pub id: i64,
    pub cycle_id: i64,
    pub compound_id: Option<i64>,
    pub compound_key: String,
    pub unit: String,
    pub start_offset_days: i64,
    pub schedule: Value,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_cycle_item_from_row(row: &DbRow) -> CoreResult<HrtCycleItem> {
    Ok(HrtCycleItem {
        id: req_int(row, "hrt_cycle_items", "id")?,
        cycle_id: req_int(row, "hrt_cycle_items", "cycle_id")?,
        compound_id: row.opt_int("compound_id"),
        compound_key: req_str(row, "hrt_cycle_items", "compound_key")?,
        unit: row
            .str("unit")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mg".to_string()),
        start_offset_days: row.opt_int("start_offset_days").unwrap_or(0),
        schedule: row
            .json("schedule")
            .ok_or_else(|| CoreError::Db("hrt_cycle_items.schedule missing".to_string()))?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtCycle {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub name: Option<String>,
    pub kind: String,
    pub start_date: Date,
    pub end_date: Option<Date>,
    pub note: Option<String>,
    pub items: Vec<HrtCycleItem>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_cycle_from_row(row: &DbRow) -> CoreResult<HrtCycle> {
    Ok(HrtCycle {
        id: req_int(row, "hrt_cycles", "id")?,
        domain: row.str("domain").unwrap_or_else(|| "hrt".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        name: row.opt_str("name"),
        kind: req_str(row, "hrt_cycles", "kind")?,
        start_date: req_date(row, "hrt_cycles", "start_date")?,
        end_date: row.opt_date("end_date"),
        note: row.opt_str("note"),
        items: Vec::new(),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtCycleTemplateItem {
    pub id: i64,
    pub template_id: i64,
    pub compound_key: String,
    pub unit: String,
    pub start_offset_days: i64,
    pub schedule: Value,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_template_item_from_row(row: &DbRow) -> CoreResult<HrtCycleTemplateItem> {
    Ok(HrtCycleTemplateItem {
        id: req_int(row, "hrt_cycle_template_items", "id")?,
        template_id: req_int(row, "hrt_cycle_template_items", "template_id")?,
        compound_key: req_str(row, "hrt_cycle_template_items", "compound_key")?,
        unit: row
            .str("unit")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mg".to_string()),
        start_offset_days: row.opt_int("start_offset_days").unwrap_or(0),
        schedule: row.json("schedule").ok_or_else(|| {
            CoreError::Db("hrt_cycle_template_items.schedule missing".to_string())
        })?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HrtCycleTemplate {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub name: String,
    pub kind: String,
    pub note: Option<String>,
    pub items: Vec<HrtCycleTemplateItem>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

pub fn hrt_template_from_row(row: &DbRow) -> CoreResult<HrtCycleTemplate> {
    Ok(HrtCycleTemplate {
        id: req_int(row, "hrt_cycle_templates", "id")?,
        domain: row.str("domain").unwrap_or_else(|| "hrt".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        name: req_str(row, "hrt_cycle_templates", "name")?,
        kind: req_str(row, "hrt_cycle_templates", "kind")?,
        note: row.opt_str("note"),
        items: Vec::new(),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}
