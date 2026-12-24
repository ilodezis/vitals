//! Row structs for the labs and genetics domains (dynamic SQL rows decoded into
//! plain Rust values).

use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vitals_core::db::{DbRow, DbRowHelpers};
use vitals_core::errors::{CoreError, CoreResult};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LabMarker {
    pub id: i64,
    pub domain: String,
    pub name: String,
    pub category: Option<String>,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub tier: i64,
    pub retest_interval_days: Option<i64>,
    pub defer_until: Option<Date>,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LabResult {
    pub id: i64,
    pub marker: String,
    pub value: f64,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub flag: Option<String>,
    pub lab_name: Option<String>,
    pub raw_payload_id: Option<i64>,
    pub note: Option<String>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeneticVariant {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub gene: String,
    pub rsid: Option<String>,
    pub genotype: Option<String>,
    pub marker: Option<String>,
    pub impact: Option<String>,
    pub impact_domain: Option<String>,
    pub interpretation: Option<String>,
    pub action_notes: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RawPayload {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub external_id: Option<String>,
    pub fetched_at: Option<DateTime>,
    pub payload: Value,
    pub processed_at: Option<DateTime>,
}

pub fn lab_marker_from_row(row: &DbRow) -> CoreResult<LabMarker> {
    Ok(LabMarker {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("lab_markers.id missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| "labs".to_string()),
        name: row
            .str("name")
            .ok_or_else(|| CoreError::Db("lab_markers.name missing".to_string()))?,
        category: row.opt_str("category"),
        unit: row.opt_str("unit"),
        ref_low: row.opt_float("ref_low"),
        ref_high: row.opt_float("ref_high"),
        tier: row.opt_int("tier").unwrap_or(2),
        retest_interval_days: row.opt_int("retest_interval_days"),
        defer_until: row.opt_date("defer_until"),
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

pub fn lab_result_from_row(row: &DbRow) -> CoreResult<LabResult> {
    Ok(LabResult {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("lab_results.id missing".to_string()))?,
        marker: row
            .str("marker")
            .ok_or_else(|| CoreError::Db("lab_results.marker missing".to_string()))?,
        value: row
            .float("value")
            .ok_or_else(|| CoreError::Db("lab_results.value missing".to_string()))?,
        unit: row.opt_str("unit"),
        ref_low: row.opt_float("ref_low"),
        ref_high: row.opt_float("ref_high"),
        flag: row.opt_str("flag"),
        lab_name: row.opt_str("lab_name"),
        raw_payload_id: row.opt_int("raw_payload_id"),
        note: row.opt_str("note"),
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("lab_results.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| "labs".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

pub fn genetic_variant_from_row(row: &DbRow) -> CoreResult<GeneticVariant> {
    Ok(GeneticVariant {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("genetic_variants.id missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| "genetics".to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        gene: row
            .str("gene")
            .ok_or_else(|| CoreError::Db("genetic_variants.gene missing".to_string()))?,
        rsid: row.opt_str("rsid"),
        genotype: row.opt_str("genotype"),
        marker: row.opt_str("marker"),
        impact: row.opt_str("impact"),
        impact_domain: row.opt_str("impact_domain"),
        interpretation: row.opt_str("interpretation"),
        action_notes: row.opt_str("action_notes"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

pub fn raw_payload_from_row(row: &DbRow) -> CoreResult<RawPayload> {
    Ok(RawPayload {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("raw_payloads.id missing".to_string()))?,
        domain: row
            .str("domain")
            .ok_or_else(|| CoreError::Db("raw_payloads.domain missing".to_string()))?,
        source: row
            .str("source")
            .ok_or_else(|| CoreError::Db("raw_payloads.source missing".to_string()))?,
        external_id: row.opt_str("external_id"),
        fetched_at: row.opt_datetime("fetched_at"),
        payload: row.json("payload").unwrap_or(Value::Null),
        processed_at: row.opt_datetime("processed_at"),
    })
}
