//! HRT compound catalog — load + validate + upsert `hrt_compounds.yaml`
//! (embedded from `vitals-core/src/assets/hrt_compounds.yaml`).

use crate::util::py_repr_str;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use vitals_core::db::{Conn, SqlVal};
use vitals_core::enums::{DOSE_UNITS, ROUTES};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::db_now;

const CATALOG_YAML: &str = include_str!("../../vitals-core/src/assets/hrt_compounds.yaml");

const VALID_CLASSES: &[&str] = &[
    "testosterone",
    "nandrolone",
    "trenbolone",
    "boldenone",
    "drostanolone",
    "methenolone",
    "dhb",
    "trestolone",
    "oral_aas",
    "ai",
    "serm",
    "support",
    "gh",
    "igf",
    "peptide",
];

const VALID_AROMATIZES: &[&str] = &["true", "false", "partial"];

const REQUIRED_KEYS: &[&str] = &[
    "name",
    "compound_class",
    "route",
    "half_life_hours",
    "active_fraction",
];

fn is_value_null(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

fn value_py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{}'", s.replace('\'', "\\'")),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(value_py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(m) => {
            let parts: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("'{}': {}", k.replace('\'', "\\'"), value_py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn value_as_str(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b {
            "true".to_string()
        } else {
            "false".to_string()
        }),
        _ => None,
    }
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Validate one catalog entry, mirroring `_validate_entry` from Python.
pub fn validate_entry(key: &str, entry: &Value) -> CoreResult<()> {
    let Value::Object(map) = entry else {
        return Err(CoreError::Validation(format!(
            "hrt_compounds.yaml: entry {} is not a mapping",
            py_repr_str(key)
        )));
    };
    let missing: Vec<String> = REQUIRED_KEYS
        .iter()
        .filter(|k| is_value_null(map.get(**k)))
        .map(|k| format!("'{}'", k))
        .collect();
    if !missing.is_empty() {
        return Err(CoreError::Validation(format!(
            "hrt_compounds.yaml: {} missing [{}]",
            py_repr_str(key),
            missing.join(", ")
        )));
    }

    let compound_class = map.get("compound_class");
    let class_str = compound_class.and_then(value_as_str).unwrap_or_default();
    if !VALID_CLASSES.contains(&class_str.as_str()) {
        let rendered = compound_class.map(value_py_repr).unwrap_or_default();
        return Err(CoreError::Validation(format!(
            "{}: invalid compound_class {}",
            key, rendered
        )));
    }

    let route = map.get("route");
    let route_str = route.and_then(value_as_str).unwrap_or_default();
    if !ROUTES.contains(&route_str.as_str()) {
        let rendered = route.map(value_py_repr).unwrap_or_default();
        return Err(CoreError::Validation(format!(
            "{}: invalid route {}",
            key, rendered
        )));
    }

    let unit_value = match map.get("dose_unit") {
        Some(v) => v.clone(),
        None => Value::String("mg".to_string()),
    };
    let unit_str = value_as_str(&unit_value).unwrap_or_default();
    if !DOSE_UNITS.contains(&unit_str.as_str()) {
        return Err(CoreError::Validation(format!(
            "{}: invalid dose_unit {}",
            key,
            value_py_repr(&unit_value)
        )));
    }

    if let Some(arom) = map.get("aromatizes") {
        if !matches!(arom, Value::Null) {
            let normalized = match arom {
                Value::Bool(true) => "true".to_string(),
                Value::Bool(false) => "false".to_string(),
                Value::String(s) => s.to_lowercase(),
                Value::Number(n) => n.to_string().to_lowercase(),
                other => value_py_repr(other).to_lowercase(),
            };
            if !VALID_AROMATIZES.contains(&normalized.as_str()) {
                return Err(CoreError::Validation(format!(
                    "{}: invalid aromatizes {}",
                    key,
                    value_py_repr(arom)
                )));
            }
        }
    }

    if let Some(Value::Array(components)) = map.get("components") {
        for comp in components {
            let Value::Object(comp_map) = comp else {
                return Err(CoreError::Validation(format!(
                    "{}: component missing ester/mg: {}",
                    key,
                    value_py_repr(comp)
                )));
            };
            let has_ester = comp_map.contains_key("ester");
            let has_mg = comp_map.contains_key("mg");
            if !has_ester || !has_mg {
                return Err(CoreError::Validation(format!(
                    "{}: component missing ester/mg: {}",
                    key,
                    value_py_repr(comp)
                )));
            }
        }
    }
    Ok(())
}

/// Parse + validate a compound catalog YAML document.
pub fn parse_compound_catalog(yaml: &str) -> CoreResult<Vec<(String, Value)>> {
    let raw: Value = serde_saphyr::from_str(yaml)
        .map_err(|e| CoreError::Validation(format!("hrt_compounds.yaml: {e}")))?;
    if matches!(raw, Value::Null) {
        return Ok(Vec::new());
    }
    let Value::Object(map) = raw else {
        return Err(CoreError::Validation(
            "hrt_compounds.yaml: top level must be a mapping of key -> entry".to_string(),
        ));
    };
    let mut items = Vec::with_capacity(map.len());
    for (key, entry) in map {
        validate_entry(&key, &entry)?;
        items.push((key, entry));
    }
    Ok(items)
}

/// Parse + validate the embedded YAML catalog (cached after the first call).
pub fn load_compound_catalog() -> CoreResult<Vec<(String, Value)>> {
    static CATALOG: std::sync::OnceLock<Result<Vec<(String, Value)>, String>> =
        std::sync::OnceLock::new();
    let cached =
        CATALOG.get_or_init(|| parse_compound_catalog(CATALOG_YAML).map_err(|e| e.to_string()));
    cached.clone().map_err(CoreError::Validation)
}

#[derive(Debug, Clone)]
pub struct NormalizedCompound {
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
    pub note: Option<String>,
}

fn opt_string(map: &Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key) {
        None | Some(Value::Null) => None,
        Some(v) => value_as_str(v),
    }
}

fn opt_float(map: &Map<String, Value>, key: &str) -> Option<f64> {
    match map.get(key) {
        None | Some(Value::Null) => None,
        Some(v) => value_as_f64(v),
    }
}

/// Normalize catalog field values the way `_normalize_values` does.
pub fn normalize_values(entry: &Value) -> CoreResult<NormalizedCompound> {
    let Value::Object(map) = entry else {
        return Err(CoreError::Validation(
            "catalog entry is not a mapping".to_string(),
        ));
    };
    let aromatizes = match map.get("aromatizes") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(true)) => Some("true".to_string()),
        Some(Value::Bool(false)) => Some("false".to_string()),
        Some(Value::String(s)) => Some(s.to_lowercase()),
        Some(v) => Some(value_py_repr(v).to_lowercase()),
    };
    let dose_unit = opt_string(map, "dose_unit").unwrap_or_else(|| "mg".to_string());
    let active_fraction = opt_float(map, "active_fraction").unwrap_or(1.0);
    let aliases = match map.get("aliases") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.clone()),
    };
    Ok(NormalizedCompound {
        name: opt_string(map, "name").unwrap_or_default(),
        name_ru: opt_string(map, "name_ru"),
        compound_class: opt_string(map, "compound_class").unwrap_or_default(),
        ester: opt_string(map, "ester"),
        route: opt_string(map, "route").unwrap_or_default(),
        dose_unit,
        conc_mg_ml: opt_float(map, "conc_mg_ml"),
        tablet_mg: opt_float(map, "tablet_mg"),
        half_life_hours: opt_float(map, "half_life_hours"),
        active_fraction,
        aromatizes,
        aliases,
        note: opt_string(map, "note"),
    })
}

fn entry_components(entry: &Value) -> CoreResult<Vec<(String, f64)>> {
    let Value::Object(map) = entry else {
        return Ok(Vec::new());
    };
    let Some(Value::Array(comps)) = map.get("components") else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(comps.len());
    for comp in comps {
        let Value::Object(cm) = comp else {
            return Err(CoreError::Validation(
                "component must be a mapping".to_string(),
            ));
        };
        let ester = cm
            .get("ester")
            .and_then(value_as_str)
            .ok_or_else(|| CoreError::Validation("component missing ester".to_string()))?;
        let mg = cm
            .get("mg")
            .and_then(value_as_f64)
            .ok_or_else(|| CoreError::Validation("component missing mg".to_string()))?;
        out.push((ester, mg));
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncCatalogResult {
    pub inserted: i64,
    pub updated: i64,
    pub total: i64,
}

/// Idempotent upsert of the embedded catalog into `hrt_compounds`, keyed on
/// `key`. Catalog-owned fields are refreshed; `active` is never overwritten.
/// Blend components are fully replaced.
pub async fn sync_catalog(conn: &mut Conn) -> CoreResult<SyncCatalogResult> {
    let catalog = load_compound_catalog()?;
    let rows = conn
        .query_all("SELECT id, key FROM hrt_compounds", vec![])
        .await?;
    let mut existing: HashMap<String, i64> = HashMap::new();
    for row in &rows {
        if let (Some(id), Some(key)) = (
            vitals_core::db::DbRowHelpers::int(row, "id"),
            vitals_core::db::DbRowHelpers::str(row, "key"),
        ) {
            existing.insert(key, id);
        }
    }

    let mut inserted = 0i64;
    let mut updated = 0i64;
    let now = db_now();
    for (key, entry) in &catalog {
        let values = normalize_values(entry)?;
        let compound_id = if let Some(&id) = existing.get(key) {
            conn.execute(
                "UPDATE hrt_compounds SET name = ?, name_ru = ?, compound_class = ?, \
                 ester = ?, route = ?, dose_unit = ?, conc_mg_ml = ?, tablet_mg = ?, \
                 half_life_hours = ?, active_fraction = ?, aromatizes = ?, aliases = ?, \
                 note = ?, updated_at = ? WHERE id = ?",
                vec![
                    SqlVal::from(values.name.as_str()),
                    SqlVal::text_opt(values.name_ru.clone()),
                    SqlVal::from(values.compound_class.as_str()),
                    SqlVal::text_opt(values.ester.clone()),
                    SqlVal::from(values.route.as_str()),
                    SqlVal::from(values.dose_unit.as_str()),
                    SqlVal::float_opt(values.conc_mg_ml),
                    SqlVal::float_opt(values.tablet_mg),
                    SqlVal::float_opt(values.half_life_hours),
                    SqlVal::Float(values.active_fraction),
                    SqlVal::text_opt(values.aromatizes.clone()),
                    SqlVal::json_opt(values.aliases.clone()),
                    SqlVal::text_opt(values.note.clone()),
                    SqlVal::DateTime(now),
                    SqlVal::Int(id),
                ],
            )
            .await?;
            updated += 1;
            id
        } else {
            let id = conn
                .insert(
                    "INSERT INTO hrt_compounds (domain, source, key, name, name_ru, \
                     compound_class, ester, route, dose_unit, conc_mg_ml, tablet_mg, \
                     half_life_hours, active_fraction, aromatizes, aliases, active, note, \
                     created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                    vec![
                        SqlVal::from("hrt"),
                        SqlVal::from("system"),
                        SqlVal::from(key.as_str()),
                        SqlVal::from(values.name.as_str()),
                        SqlVal::text_opt(values.name_ru.clone()),
                        SqlVal::from(values.compound_class.as_str()),
                        SqlVal::text_opt(values.ester.clone()),
                        SqlVal::from(values.route.as_str()),
                        SqlVal::from(values.dose_unit.as_str()),
                        SqlVal::float_opt(values.conc_mg_ml),
                        SqlVal::float_opt(values.tablet_mg),
                        SqlVal::float_opt(values.half_life_hours),
                        SqlVal::Float(values.active_fraction),
                        SqlVal::text_opt(values.aromatizes.clone()),
                        SqlVal::json_opt(values.aliases.clone()),
                        SqlVal::Bool(true),
                        SqlVal::text_opt(values.note.clone()),
                        SqlVal::DateTime(now),
                        SqlVal::DateTime(now),
                    ],
                )
                .await?;
            inserted += 1;
            id
        };

        conn.execute(
            "DELETE FROM hrt_compound_components WHERE compound_id = ?",
            vec![SqlVal::Int(compound_id)],
        )
        .await?;
        let components = entry_components(entry)?;
        for (ester, mg) in components {
            conn.insert(
                "INSERT INTO hrt_compound_components (compound_id, ester, mg, created_at, \
                 updated_at) VALUES (?, ?, ?, ?, ?) RETURNING id",
                vec![
                    SqlVal::Int(compound_id),
                    SqlVal::from(ester.as_str()),
                    SqlVal::Float(mg),
                    SqlVal::DateTime(now),
                    SqlVal::DateTime(now),
                ],
            )
            .await?;
        }
    }

    let total = catalog.len() as i64;
    tracing::info!(
        "hrt_catalog.sync_catalog: {} inserted, {} updated (of {} total)",
        inserted,
        updated,
        total
    );
    Ok(SyncCatalogResult {
        inserted,
        updated,
        total,
    })
}
