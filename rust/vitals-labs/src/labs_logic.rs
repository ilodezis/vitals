//! Pure lab-domain logic: flags, units, rule-scale conversion, plausibility,
//! marker normalization and extraction-row normalization. Mirrors
//! `vitals/services/labs_service.py` (pure sections).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::labs_data;
use crate::models::{LabMarker, LabResult};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Results within this many days before the latest collection date (inclusive)
/// belong to the latest draw.
pub const LATEST_WINDOW_DAYS: i64 = 7;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LabFreshness {
    Latest,
    Retest,
    Archive,
}

impl LabFreshness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Retest => "retest",
            Self::Archive => "archive",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupedLabResult {
    pub result: LabResult,
    pub history: Vec<LabResult>,
    pub flag: Option<String>,
    pub freshness: LabFreshness,
}

#[derive(Debug, Clone)]
pub struct LabsGrouping {
    pub max_date: Option<Date>,
    pub items: Vec<GroupedLabResult>,
    pub out_of_range_count: usize,
}

/// Classify `value` against its reference range. Returns a `LabFlag` value, or
/// `None` when no range is known. Either bound may be absent. "Critical" scales
/// with the range width for a two-sided range, else with a relative margin off
/// the known bound.
pub fn compute_flag_with(
    value: f64,
    ref_low: Option<f64>,
    ref_high: Option<f64>,
    width_factor: f64,
    critical_margin: f64,
) -> Option<String> {
    if ref_low.is_none() && ref_high.is_none() {
        return None;
    }
    let width = match (ref_low, ref_high) {
        (Some(lo), Some(hi)) if hi > lo => Some(hi - lo),
        _ => None,
    };

    if let Some(lo) = ref_low {
        if value < lo {
            let critical = match width {
                Some(w) => value < lo - width_factor * w,
                None => value <= lo * (1.0 - critical_margin),
            };
            return Some(if critical { "critical_low" } else { "low" }.to_string());
        }
    }
    if let Some(hi) = ref_high {
        if value > hi {
            let critical = match width {
                Some(w) => value > hi + width_factor * w,
                None => value >= hi * (1.0 + critical_margin),
            };
            return Some(if critical { "critical_high" } else { "high" }.to_string());
        }
    }
    Some("normal".to_string())
}

/// Classify against a reference range using the default critical thresholds.
pub fn compute_flag(value: f64, ref_low: Option<f64>, ref_high: Option<f64>) -> Option<String> {
    compute_flag_with(
        value,
        ref_low,
        ref_high,
        labs_data::CRITICAL_WIDTH_FACTOR,
        labs_data::CRITICAL_MARGIN,
    )
}

/// A canonical key for comparing units: two results whose units share a class
/// are on the same scale. `None` when no unit was given.
pub fn unit_class(unit: Option<&str>) -> Option<String> {
    let unit = unit?;
    let lowered = unit
        .trim()
        .to_lowercase()
        .replace('ё', "е")
        .replace(' ', "");
    if lowered.is_empty() {
        return None;
    }
    let folded = lowered
        .replace('*', "^")
        .replace('×', "")
        .replace("х10", "10")
        .replace("x10", "10");
    Some(
        labs_data::unit_class_lookup(&folded)
            .map(|s| s.to_string())
            .unwrap_or(folded),
    )
}

/// True unless both units are known and on different scales.
pub fn units_compatible(a: Option<&str>, b: Option<&str>) -> bool {
    match (unit_class(a), unit_class(b)) {
        (Some(ca), Some(cb)) => ca == cb,
        _ => true,
    }
}

/// True when both units are scales `_RULE_SCALE` converts between for `marker`.
pub fn convertible(marker: &str, a: Option<&str>, b: Option<&str>) -> bool {
    let Some((canonical, factors)) = labs_data::rule_scale(marker) else {
        return false;
    };
    let ca = unit_class(a);
    let cb = unit_class(b);
    let known = |cls: Option<String>| match cls {
        Some(c) => c == canonical || factors.iter().any(|(u, _)| *u == c),
        None => false,
    };
    known(ca) && known(cb)
}

fn round_to(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10_f64.powi(decimals.min(15) as i32);
    let rounded = (value * factor).round_ties_even() / factor;
    if rounded == 0.0 || !rounded.is_finite() {
        if rounded == 0.0 {
            0.0
        } else {
            value
        }
    } else {
        rounded
    }
}

/// `value` in the unit conflict rules for `marker` are written in, or `None`
/// when its unit is known but cannot be converted.
pub fn rule_value(marker: &str, value: f64, unit: Option<&str>) -> Option<f64> {
    let Some((canonical, factors)) = labs_data::rule_scale(marker) else {
        return Some(value);
    };
    let Some(cls) = unit_class(unit) else {
        return Some(value);
    };
    if cls == canonical {
        return Some(value);
    }
    factors
        .iter()
        .find(|(u, _)| *u == cls)
        .map(|(_, factor)| round_to(value * *factor, 4))
}

/// True when `value` cannot be a real measurement of `marker` in `unit`: a
/// percentage outside 0-100, or beyond physiological bounds.
pub fn is_implausible(marker: &str, value: f64, unit: Option<&str>) -> bool {
    let cls = unit_class(unit);
    if cls.as_deref() == Some("%") && !(0.0..=100.0).contains(&value) {
        return true;
    }
    if let Some(cls) = cls {
        if let Some((lo, hi)) = labs_data::plausible_bounds(marker, &cls) {
            return value < lo || value > hi;
        }
    }
    false
}

/// `compute_flag`, except that an implausible value is `suspect` whatever its
/// range says.
pub fn lab_flag(
    marker: &str,
    value: f64,
    unit: Option<&str>,
    ref_low: Option<f64>,
    ref_high: Option<f64>,
) -> Option<String> {
    if is_implausible(marker, value, unit) {
        return Some("suspect".to_string());
    }
    compute_flag(value, ref_low, ref_high)
}

/// The reference range a stored result is judged against: its own, else the
/// catalog's when the units agree.
pub fn effective_range(row: &LabResult, catalog: Option<&LabMarker>) -> (Option<f64>, Option<f64>) {
    if row.ref_low.is_some() || row.ref_high.is_some() {
        return (row.ref_low, row.ref_high);
    }
    if let Some(cat) = catalog {
        if units_compatible(cat.unit.as_deref(), row.unit.as_deref()) {
            return (cat.ref_low, cat.ref_high);
        }
    }
    (None, None)
}

/// The flag of a stored result as it reads now (recomputed over effective range
/// and plausibility; stored flag kept only when no range is known and the value
/// is plausible).
pub fn effective_flag(row: &LabResult, catalog: Option<&LabMarker>) -> Option<String> {
    let (low, high) = effective_range(row, catalog);
    if low.is_none()
        && high.is_none()
        && !is_implausible(&row.marker, row.value, row.unit.as_deref())
    {
        return row.flag.clone();
    }
    lab_flag(&row.marker, row.value, row.unit.as_deref(), low, high)
}

pub fn is_out_of_range(flag: Option<&str>) -> bool {
    matches!(
        flag,
        Some("low" | "high" | "critical_low" | "critical_high")
    )
}

pub fn is_critical(flag: Option<&str>) -> bool {
    matches!(flag, Some("critical_low" | "critical_high"))
}

/// Standardize spelling, casing and known synonym names of a marker.
pub fn normalize_marker(name: &str) -> String {
    let cleaned = name.trim().replace('ё', "е").replace('Ё', "Е");
    if cleaned.is_empty() {
        return String::new();
    }
    let lowered = cleaned.to_lowercase();
    if let Some(alias) = labs_data::marker_alias(&lowered) {
        return alias.to_string();
    }
    let first_word = cleaned.split_whitespace().next().unwrap_or("");
    if first_word.chars().skip(1).any(|ch| ch.is_uppercase()) {
        return cleaned;
    }
    let mut chars = cleaned.chars();
    match chars.next() {
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(&cleaned[first.len_utf8()..]);
            out
        }
        None => String::new(),
    }
}

/// Fold a unit spelling for suffix comparison, matching `unit_class`.
fn fold_unit_token(unit: &str) -> String {
    unit.trim()
        .to_lowercase()
        .replace('ё', "е")
        .replace(' ', "")
        .replace('*', "^")
        .replace('×', "")
        .replace("х10", "10")
        .replace("x10", "10")
}

fn looks_like_unit_suffix(inner: &str, row_unit: Option<&str>) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return false;
    }
    let folded = fold_unit_token(trimmed);
    if labs_data::unit_class_lookup(&folded).is_some() {
        return true;
    }
    if trimmed.contains('/') || trimmed.contains('%') {
        return true;
    }
    if let Some(u) = row_unit {
        let u_folded = fold_unit_token(u);
        if !u_folded.is_empty() && u_folded == folded {
            return true;
        }
    }
    false
}

/// Normalized base key for detecting the same marker recorded under another unit.
/// Strips a single trailing parenthetical when it looks like a unit, preserving
/// non-unit qualifiers such as `(25-OH)`.
pub fn base_marker_key(name: &str) -> String {
    base_marker_key_with_unit(name, None)
}

fn base_marker_key_with_unit(name: &str, row_unit: Option<&str>) -> String {
    let norm = normalize_marker(name);
    let stripped = match norm.strip_suffix(')') {
        Some(without_close) => match without_close.rsplit_once(" (") {
            Some((prefix, inner)) if looks_like_unit_suffix(inner, row_unit) => prefix.trim_end(),
            _ => norm.as_str(),
        },
        None => norm.as_str(),
    };
    stripped.to_lowercase()
}

/// Group all lab results by canonical marker name, compute effective flags, and
/// classify each marker's latest result into `latest`, `retest`, or `archive`.
/// Histories of `normalize_marker`-equivalent names (such as `ё`/`е` spellings)
/// are merged without mutating stored rows; distinct unit variants stay separate.
pub fn group_lab_results(
    all_results: &[LabResult],
    catalog: &HashMap<String, LabMarker>,
) -> LabsGrouping {
    let mut norm_catalog: HashMap<String, &LabMarker> = HashMap::with_capacity(catalog.len());
    for marker in catalog.values() {
        norm_catalog
            .entry(normalize_marker(&marker.name))
            .or_insert(marker);
    }

    let mut buckets: BTreeMap<String, Vec<LabResult>> = BTreeMap::new();
    for row in all_results {
        buckets
            .entry(normalize_marker(&row.marker))
            .or_default()
            .push(row.clone());
    }

    let mut raw_items: Vec<(String, LabResult, Vec<LabResult>, Option<String>)> =
        Vec::with_capacity(buckets.len());
    for (canonical, mut history) in buckets {
        history.sort_by_key(|r| (r.date, r.id));
        let Some(result) = history.last().cloned() else {
            continue;
        };
        let cat = catalog
            .get(&result.marker)
            .or_else(|| norm_catalog.get(&canonical).copied());
        let flag = effective_flag(&result, cat);
        raw_items.push((canonical, result, history, flag));
    }

    let max_date = raw_items.iter().map(|(_, r, _, _)| r.date).max();
    let is_latest = |date: Date| -> bool {
        match max_date {
            Some(max_d) => {
                let days = date.until(max_d).map(|s| s.get_days()).unwrap_or(i32::MAX);
                i64::from(days) <= LATEST_WINDOW_DAYS
            }
            None => false,
        }
    };

    let mut fresh_base_keys: HashSet<String> = HashSet::new();
    for (_, result, _, _) in &raw_items {
        if is_latest(result.date) {
            fresh_base_keys.insert(base_marker_key_with_unit(
                &result.marker,
                result.unit.as_deref(),
            ));
        }
    }

    let mut out_of_range_count = 0usize;
    let mut items = Vec::with_capacity(raw_items.len());
    for (_, result, history, flag) in raw_items {
        let out = is_out_of_range(flag.as_deref());
        let freshness = if is_latest(result.date) {
            if out {
                out_of_range_count += 1;
            }
            LabFreshness::Latest
        } else {
            let base = base_marker_key_with_unit(&result.marker, result.unit.as_deref());
            if out && !fresh_base_keys.contains(&base) {
                LabFreshness::Retest
            } else {
                LabFreshness::Archive
            }
        };
        items.push(GroupedLabResult {
            result,
            history,
            flag,
            freshness,
        });
    }

    LabsGrouping {
        max_date,
        items,
        out_of_range_count,
    }
}

/// Normalized editable marker row from a vision extraction preview.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtractedRow {
    pub marker: String,
    pub value: f64,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
}

/// Pure: turn a raw vision dict into normalized, editable marker rows. Rows
/// without a marker or numeric value are dropped.
pub fn normalize_extracted(extracted: &Value) -> Vec<ExtractedRow> {
    let mut rows = Vec::new();
    let Some(results) = extracted.get("results").and_then(|v| v.as_array()) else {
        return rows;
    };
    for item in results {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let marker = obj
            .get("marker")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let value = parse_num_value(obj.get("value"));
        let Some(value) = value else {
            continue;
        };
        if marker.is_empty() {
            continue;
        }
        rows.push(ExtractedRow {
            marker: normalize_marker(&marker),
            value,
            unit: obj
                .get("unit")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            ref_low: parse_num_value(obj.get("ref_low")),
            ref_high: parse_num_value(obj.get("ref_high")),
        });
    }
    rows
}

/// Parse a numeric JSON value, rejecting non-finite numbers (`NaN`, `±Inf`).
pub fn parse_num_value(v: Option<&Value>) -> Option<f64> {
    let parsed = match v? {
        Value::Null => None,
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            s.trim().parse::<f64>().ok()
        }
        _ => None,
    };
    parsed.filter(|x| x.is_finite())
}

/// Python `_parse_date`: parse first 10 chars as ISO date, silently None.
pub fn parse_date_value(v: Option<&Value>) -> Option<Date> {
    let s = v?.as_str()?;
    if s.is_empty() {
        return None;
    }
    let head: String = s.chars().take(10).collect();
    Date::strptime("%Y-%m-%d", &head).ok()
}

/// Python `format(value, "g")` (precision 6), used for alert messages.
pub fn format_general(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    const PRECISION: i32 = 6;
    let neg = value.is_sign_negative();
    // Round to PRECISION significant digits in scientific form first.
    let sci = format!("{:.*e}", (PRECISION - 1) as usize, value.abs());
    let (mantissa, exp_str) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let body = if !(-4..PRECISION).contains(&exp) {
        let mant = strip_trailing_zeros(mantissa);
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", mant, sign, exp.abs())
    } else {
        let decimals = (PRECISION - 1 - exp).max(0) as usize;
        let fixed = format!("{:.*}", decimals, value.abs());
        strip_trailing_zeros(&fixed)
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

fn strip_trailing_zeros(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Choose the smallest decimal precision in `min..=3` where `value` remains
/// distinguishable from any violated bound and distinct bounds remain
/// distinguishable from each other. Uses ties-to-even rounding to match display
/// formatters so rendered numbers never contradict the flag.
pub fn display_decimals(value: f64, lo: Option<f64>, hi: Option<f64>) -> usize {
    let base = if !value.is_finite() {
        1
    } else if value.abs() < 1.0 {
        2
    } else if value.abs() < 100.0 {
        1
    } else {
        0
    };
    const MAX_DECIMALS: usize = 3;
    for d in base..=MAX_DECIMALS {
        let rv = round_to(value, d);
        let lo_ok = match lo.filter(|x| x.is_finite()) {
            Some(l) if value < l => rv < round_to(l, d),
            _ => true,
        };
        let hi_ok = match hi.filter(|x| x.is_finite()) {
            Some(h) if value > h => rv > round_to(h, d),
            _ => true,
        };
        let bounds_ok = match (lo, hi) {
            (Some(l), Some(h)) if l.is_finite() && h.is_finite() && l < h => {
                round_to(l, d) < round_to(h, d)
            }
            _ => true,
        };
        if lo_ok && hi_ok && bounds_ok {
            return d;
        }
    }
    MAX_DECIMALS
}

/// Round helper matching Python `round(x, n)` for display bounds.
pub fn round_decimals(value: f64, decimals: usize) -> f64 {
    round_to(value, decimals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_general_matches_python_g() {
        assert_eq!(format_general(51.5), "51.5");
        assert_eq!(format_general(51.0), "51");
        assert_eq!(format_general(1000000.0), "1e+06");
        assert_eq!(format_general(0.0001), "0.0001");
        assert_eq!(format_general(0.00001), "1e-05");
        assert_eq!(format_general(1234567.0), "1.23457e+06");
    }
}
