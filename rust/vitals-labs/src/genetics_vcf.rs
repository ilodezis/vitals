//! VCF parsing core and curated SNP catalog for the genetics module (pure, no
//! DB). Mirrors `vitals/services/genetics_vcf.py`.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use serde_json::{Map, Value};

const SNPS_YAML: &str = include_str!("../../vitals-core/src/assets/genetics_snps.yaml");

const VALID_BASES: [&str; 4] = ["A", "C", "G", "T"];
const VALID_STRANDS: [&str; 2] = ["+", "-"];
const VALID_DOMAINS: &[&str] = vitals_core::enums::DOMAINS;
const VALID_EVIDENCE: [&str; 3] = ["A", "B", "C"];
const VALID_MARKER_ON: [&str; 2] = ["any", "hom"];

const REQUIRED_KEYS: [&str; 12] = [
    "gene",
    "chrom",
    "strand",
    "ref_grch38",
    "effect_allele",
    "category",
    "impact_domain",
    "evidence",
    "source",
    "impact",
    "interpretation",
    "action_notes",
];

/// One validated curated SNP entry.
#[derive(Debug, Clone, PartialEq)]
pub struct SnpInfo {
    pub gene: String,
    pub chrom: String,
    pub strand: String,
    pub ref_grch38: String,
    pub effect_allele: String,
    pub category: String,
    pub impact_domain: String,
    pub evidence: String,
    pub source: String,
    pub impact: String,
    pub interpretation: String,
    pub action_notes: String,
    pub marker: Option<String>,
    pub marker_on: Option<String>,
    pub marker_by_effect_copies: Option<BTreeMap<u8, String>>,
}

impl SnpInfo {
    pub fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("gene".into(), serde_json::json!(self.gene));
        m.insert("chrom".into(), serde_json::json!(self.chrom));
        m.insert("strand".into(), serde_json::json!(self.strand));
        m.insert("ref_grch38".into(), serde_json::json!(self.ref_grch38));
        m.insert(
            "effect_allele".into(),
            serde_json::json!(self.effect_allele),
        );
        m.insert("category".into(), serde_json::json!(self.category));
        m.insert(
            "impact_domain".into(),
            serde_json::json!(self.impact_domain),
        );
        m.insert("evidence".into(), serde_json::json!(self.evidence));
        m.insert("source".into(), serde_json::json!(self.source));
        m.insert("impact".into(), serde_json::json!(self.impact));
        m.insert(
            "interpretation".into(),
            serde_json::json!(self.interpretation),
        );
        m.insert("action_notes".into(), serde_json::json!(self.action_notes));
        if let Some(marker) = &self.marker {
            m.insert("marker".into(), serde_json::json!(marker));
        }
        if let Some(marker_on) = &self.marker_on {
            m.insert("marker_on".into(), serde_json::json!(marker_on));
        }
        if let Some(by_copies) = &self.marker_by_effect_copies {
            let mut map = serde_json::Map::new();
            for (k, v) in by_copies {
                map.insert(k.to_string(), serde_json::json!(v));
            }
            m.insert(
                "marker_by_effect_copies".into(),
                serde_json::Value::Object(map),
            );
        }
        serde_json::Value::Object(m)
    }
}

fn json_str(value: &Value, rsid: &str, key: &str) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        _ => Err(format!(
            "genetics_snps.yaml: {rsid} invalid {key} (expected string)"
        )),
    }
}

/// Validate one catalog entry and decode it into [`SnpInfo`].
pub fn validate_entry(rsid: &str, entry: &Value) -> Result<SnpInfo, String> {
    let mut is_rsid = rsid.starts_with("rs") && rsid.len() > 2;
    if is_rsid {
        is_rsid = rsid[2..].chars().all(|c| c.is_ascii_digit());
    }
    if !is_rsid {
        return Err(format!("genetics_snps.yaml: invalid rsID key '{}'", rsid));
    }
    let map = match entry {
        Value::Object(m) => m,
        _ => return Err(format!("genetics_snps.yaml: {rsid} is not a mapping")),
    };

    let missing: Vec<&str> = REQUIRED_KEYS
        .iter()
        .filter(|k| match map.get(**k) {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(Value::Number(n)) => n.as_i64() == Some(0),
            Some(Value::Bool(b)) => !*b,
            Some(Value::Array(s)) => s.is_empty(),
            Some(Value::Object(m)) => m.is_empty(),
        })
        .copied()
        .collect();
    if !missing.is_empty() {
        let list: Vec<String> = missing.iter().map(|k| format!("\"{k}\"")).collect();
        return Err(format!(
            "genetics_snps.yaml: {rsid} missing required keys [{}]",
            list.join(", ")
        ));
    }

    let fields: Result<Vec<String>, String> = REQUIRED_KEYS
        .iter()
        .map(|k| {
            let raw = map.get(*k).unwrap_or(&Value::Null);
            json_str(raw, rsid, k)
        })
        .collect();
    let fields = fields?;
    let gene = fields[0].clone();
    let chrom = fields[1].clone();
    let strand = fields[2].clone();
    let ref_grch38 = fields[3].clone();
    let effect_allele = fields[4].clone();
    let category = fields[5].clone();
    let impact_domain = fields[6].clone();
    let evidence = fields[7].clone();
    let source = fields[8].clone();
    let impact = fields[9].clone();
    let interpretation = fields[10].clone();
    let action_notes = fields[11].clone();

    if gene.chars().count() > 64 {
        return Err(format!("genetics_snps.yaml: {rsid} gene exceeds 64 chars"));
    }
    if impact.chars().count() > 128 {
        return Err(format!(
            "genetics_snps.yaml: {rsid} impact exceeds 128 chars"
        ));
    }
    if !VALID_STRANDS.contains(&strand.as_str()) {
        return Err(format!(
            "genetics_snps.yaml: {rsid} invalid strand '{strand}'"
        ));
    }
    if !VALID_BASES.contains(&ref_grch38.as_str()) {
        return Err(format!(
            "genetics_snps.yaml: {rsid} invalid ref_grch38 '{ref_grch38}'"
        ));
    }
    if !VALID_BASES.contains(&effect_allele.as_str()) {
        return Err(format!(
            "genetics_snps.yaml: {rsid} invalid effect_allele '{effect_allele}'"
        ));
    }
    if !VALID_DOMAINS.contains(&impact_domain.as_str()) {
        return Err(format!(
            "genetics_snps.yaml: {rsid} invalid impact_domain '{impact_domain}'"
        ));
    }
    if !VALID_EVIDENCE.contains(&evidence.as_str()) {
        return Err(format!(
            "genetics_snps.yaml: {rsid} invalid evidence '{evidence}'"
        ));
    }

    let has_marker = map.contains_key("marker");
    let has_by_copies = map.contains_key("marker_by_effect_copies");
    if has_marker && has_by_copies {
        return Err(format!(
            "genetics_snps.yaml: {rsid} cannot define both marker and marker_by_effect_copies"
        ));
    }

    let mut marker = None;
    let mut marker_on = None;
    if has_marker {
        let raw_marker = map.get("marker").unwrap_or(&Value::Null);
        let slug = match raw_marker {
            Value::String(s) if !s.is_empty() && s.chars().count() <= 64 => s.clone(),
            other => {
                return Err(format!(
                    "genetics_snps.yaml: {rsid} invalid marker {other:?}"
                ))
            }
        };
        let on = match map.get("marker_on") {
            Some(Value::String(s)) if VALID_MARKER_ON.contains(&s.as_str()) => s.clone(),
            other => {
                return Err(format!(
                    "genetics_snps.yaml: {rsid} invalid marker_on {other:?}"
                ))
            }
        };
        marker = Some(slug);
        marker_on = Some(on);
    }

    let mut marker_by_effect_copies = None;
    if has_by_copies {
        let raw_mapping = map.get("marker_by_effect_copies").unwrap_or(&Value::Null);
        let mapping = match raw_mapping {
            Value::Object(m) if !m.is_empty() => m,
            _ => {
                return Err(format!(
                    "genetics_snps.yaml: {rsid} marker_by_effect_copies must be a non-empty map"
                ))
            }
        };
        let mut out = BTreeMap::new();
        for (k, v) in mapping {
            let copies = k.parse::<i64>().ok().filter(|c| k == &c.to_string());
            let Some(copies) = copies else {
                return Err(format!(
                    "genetics_snps.yaml: {rsid} invalid copy count key {k:?}"
                ));
            };
            if !(0..=2).contains(&copies) {
                return Err(format!(
                    "genetics_snps.yaml: {rsid} invalid copy count key {copies}"
                ));
            }
            let slug = match v {
                Value::String(s) if !s.is_empty() && s.chars().count() <= 64 => s,
                other => {
                    return Err(format!(
                        "genetics_snps.yaml: {rsid} invalid marker slug {other:?}"
                    ))
                }
            };
            out.insert(copies as u8, slug.clone());
        }
        marker_by_effect_copies = Some(out);
    }

    Ok(SnpInfo {
        gene,
        chrom,
        strand,
        ref_grch38,
        effect_allele,
        category,
        impact_domain,
        evidence,
        source,
        impact,
        interpretation,
        action_notes,
        marker,
        marker_on,
        marker_by_effect_copies,
    })
}

/// Parse and validate a SNP catalog YAML document.
pub fn validate_snp_catalog(yaml: &str) -> Result<BTreeMap<String, SnpInfo>, String> {
    let raw: Value = serde_saphyr::from_str(yaml)
        .map_err(|e| format!("genetics_snps.yaml: invalid YAML: {e}"))?;
    let map = match raw {
        Value::Object(m) => m,
        Value::Null => Map::new(),
        _ => return Err("genetics_snps.yaml: top-level object must be a mapping".to_string()),
    };
    let mut catalog = BTreeMap::new();
    for (rsid, v) in map {
        let info = validate_entry(&rsid, &v)?;
        catalog.insert(rsid, info);
    }
    Ok(catalog)
}

/// Fallible load and validation of the curated SNP catalog from the embedded YAML asset.
pub fn try_load_snp_catalog() -> Result<&'static BTreeMap<String, SnpInfo>, &'static str> {
    static CATALOG: OnceLock<Result<BTreeMap<String, SnpInfo>, String>> = OnceLock::new();
    match CATALOG.get_or_init(|| validate_snp_catalog(SNPS_YAML)) {
        Ok(cat) => Ok(cat),
        Err(err) => Err(err.as_str()),
    }
}

/// Load and validate the curated SNP catalog from the embedded YAML asset.
pub fn load_snp_catalog() -> &'static BTreeMap<String, SnpInfo> {
    match try_load_snp_catalog() {
        Ok(cat) => cat,
        Err(e) => {
            tracing::error!("embedded genetics_snps.yaml is invalid: {e}");
            static EMPTY: OnceLock<BTreeMap<String, SnpInfo>> = OnceLock::new();
            EMPTY.get_or_init(BTreeMap::new)
        }
    }
}

/// Backward-compatible alias matching Python's module-level `INTERPRETATIONS`.
pub fn interpretations() -> &'static BTreeMap<String, SnpInfo> {
    load_snp_catalog()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVariant {
    pub rsid: String,
    pub ref_allele: String,
    pub alt: String,
    pub genotype: String,
}

impl ParsedVariant {
    pub fn new(
        rsid: impl Into<String>,
        ref_allele: impl Into<String>,
        alt: impl Into<String>,
        genotype: impl Into<String>,
    ) -> Self {
        Self {
            rsid: rsid.into(),
            ref_allele: ref_allele.into(),
            alt: alt.into(),
            genotype: genotype.into(),
        }
    }

    /// Python attribute alias (`variant.ref`).
    pub fn ref_field(&self) -> &str {
        &self.ref_allele
    }
}

/// Fields produced by [`interpret`], mirroring the Python dict (only set keys
/// are included by [`InterpretedVariant::to_json_map`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InterpretedVariant {
    pub gene: String,
    pub rsid: String,
    pub genotype: String,
    pub impact: Option<String>,
    pub impact_domain: Option<String>,
    pub interpretation: Option<String>,
    pub action_notes: Option<String>,
    pub marker: Option<String>,
}

impl InterpretedVariant {
    pub fn to_json_map(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        map.insert("gene".into(), serde_json::json!(self.gene));
        map.insert("rsid".into(), serde_json::json!(self.rsid));
        map.insert("genotype".into(), serde_json::json!(self.genotype));
        if let Some(v) = &self.impact {
            map.insert("impact".into(), serde_json::json!(v));
        }
        if let Some(v) = &self.impact_domain {
            map.insert("impact_domain".into(), serde_json::json!(v));
        }
        if let Some(v) = &self.interpretation {
            map.insert("interpretation".into(), serde_json::json!(v));
        }
        if let Some(v) = &self.action_notes {
            map.insert("action_notes".into(), serde_json::json!(v));
        }
        if let Some(v) = &self.marker {
            map.insert("marker".into(), serde_json::json!(v));
        }
        map
    }

    pub fn marker(&self) -> Option<&str> {
        self.marker.as_deref()
    }
}

/// Map a GT subfield (e.g. '0/1', '1|1', '1') to an allele string.
pub fn genotype_from_gt(gt_field: &str, ref_allele: &str, alts: &[String]) -> String {
    let normalized = gt_field.replace('|', "/");
    let raw: Vec<&str> = normalized.split('/').collect();
    let mut alleles: Vec<&str> = vec![ref_allele];
    alleles.extend(alts.iter().map(|s| s.as_str()));
    let mut out: Vec<&str> = Vec::with_capacity(raw.len());
    for token in raw {
        if token == "." || token.is_empty() || !token.chars().all(|c| c.is_ascii_digit()) {
            out.push(".");
            continue;
        }
        let allele = token
            .parse::<usize>()
            .ok()
            .and_then(|idx| alleles.get(idx).copied())
            .unwrap_or(".");
        out.push(allele);
    }
    if out.is_empty() {
        "./.".to_string()
    } else {
        out.join("/")
    }
}

/// Fast zero-allocation extractor for the VCF ID column (`cols[2]`).
/// Returns `None` for headers, blank lines, short rows, or non-rsID identifiers.
pub fn vcf_line_rsid(line: &str) -> Option<&str> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut cols = trimmed.split('\t');
    let _chrom = cols.next()?;
    let _pos = cols.next()?;
    let id = cols.next()?.trim();
    if is_valid_rsid(id) {
        Some(id)
    } else {
        None
    }
}

fn is_valid_rsid(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() > 2
        && (bytes[0] == b'r' || bytes[0] == b'R')
        && (bytes[1] == b's' || bytes[1] == b'S')
        && bytes[2..].iter().all(|b| b.is_ascii_digit())
}

/// Parse one VCF data line into a ParsedVariant, or None for headers/blanks/
/// lines without a numeric rsID or genotype.
pub fn parse_vcf_line(line: &str) -> Option<ParsedVariant> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let cols: Vec<&str> = trimmed.split('\t').collect();
    if cols.len() < 10 {
        return None;
    }
    let rsid_raw = cols[2].trim();
    if !is_valid_rsid(rsid_raw) {
        return None;
    }
    let rsid = rsid_raw.to_ascii_lowercase();
    let ref_allele = cols[3].trim().to_uppercase();
    let alts: Vec<String> = cols[4]
        .split(',')
        .map(|a| a.trim().to_uppercase())
        .filter(|a| !a.is_empty() && a != ".")
        .collect();
    let fmt: Vec<&str> = cols[8].split(':').collect();
    let sample: Vec<&str> = cols[9].split(':').collect();
    let gt_idx = fmt.iter().position(|f| *f == "GT")?;
    let gt = sample.get(gt_idx).copied().unwrap_or("./.");
    let genotype = genotype_from_gt(gt, &ref_allele, &alts);
    let alt = if alts.is_empty() {
        ".".to_string()
    } else {
        alts.join(",")
    };
    Some(ParsedVariant {
        rsid,
        ref_allele,
        alt,
        genotype,
    })
}

/// Split a genotype string ('G/A', 'G|A', 'T', 'CT') into uppercase bases,
/// ignoring missing calls ('.').
pub fn extract_gt_alleles(genotype: &str) -> Vec<String> {
    let gt = genotype.trim().to_uppercase();
    if gt.is_empty() {
        return Vec::new();
    }
    if gt.contains('/') || gt.contains('|') {
        let normalized = gt.replace('|', "/");
        return normalized
            .split('/')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty() && t != ".")
            .collect();
    }
    let chars: Vec<char> = gt.chars().collect();
    if (chars.len() == 1 || chars.len() == 2)
        && chars.iter().all(|c| matches!(c, 'A' | 'C' | 'G' | 'T'))
    {
        return chars.into_iter().map(|c| c.to_string()).collect();
    }
    Vec::new()
}

fn complement(base: &str) -> Option<&'static str> {
    match base {
        "A" => Some("T"),
        "T" => Some("A"),
        "C" => Some("G"),
        "G" => Some("C"),
        _ => None,
    }
}

fn is_palindromic_pair(a: &str, b: &str) -> bool {
    (a == "A" && b == "T")
        || (a == "T" && b == "A")
        || (a == "C" && b == "G")
        || (a == "G" && b == "C")
}

/// Return the allele letter to match against `variant.genotype`, handling
/// reverse-strand records for non-palindromic SNPs.
pub fn resolve_target_effect_allele(variant: &ParsedVariant, info: &SnpInfo) -> String {
    let effect = info.effect_allele.as_str();
    let ref_g = info.ref_grch38.as_str();

    let mut observed: HashSet<String> = HashSet::new();
    if !variant.ref_allele.is_empty() && variant.ref_allele != "." {
        observed.insert(variant.ref_allele.to_uppercase());
    }
    for a in variant.alt.split(',') {
        let a = a.trim().to_uppercase();
        if !a.is_empty() && a != "." {
            observed.insert(a);
        }
    }
    for a in extract_gt_alleles(&variant.genotype) {
        observed.insert(a);
    }

    if observed.contains(effect) || observed.contains(ref_g) {
        return effect.to_string();
    }
    if is_palindromic_pair(ref_g, effect) {
        return effect.to_string();
    }
    let comp_effect = complement(effect);
    let comp_ref = complement(ref_g);
    if let Some(ce) = comp_effect {
        if observed.contains(ce) || comp_ref.map(|cr| observed.contains(cr)).unwrap_or(false) {
            return ce.to_string();
        }
    }
    effect.to_string()
}

/// Count copies (0, 1, 2) of `effect_allele` in `variant.genotype`; `None`
/// when missing/unparseable. Haploid chrX calls map to 2/0.
pub fn count_effect_copies(variant: &ParsedVariant, info: &SnpInfo) -> Option<u8> {
    let gt_alleles = extract_gt_alleles(&variant.genotype);
    if gt_alleles.is_empty() {
        return None;
    }
    let target = resolve_target_effect_allele(variant, info);
    if gt_alleles.len() == 1 {
        if info.chrom.to_uppercase() == "X" {
            return Some(if gt_alleles[0] == target { 2 } else { 0 });
        }
        return None;
    }
    if gt_alleles.len() == 2 {
        return Some(gt_alleles.iter().filter(|a| **a == target).count() as u8);
    }
    None
}

/// Build the `genetic_variants` field set for a parsed variant.
pub fn interpret(variant: &ParsedVariant) -> InterpretedVariant {
    let rsid = variant.rsid.to_lowercase();
    let mut fields = InterpretedVariant {
        gene: "unknown".to_string(),
        rsid: rsid.clone(),
        genotype: variant.genotype.clone(),
        ..Default::default()
    };
    let Some(info) = load_snp_catalog().get(&rsid) else {
        return fields;
    };

    fields.gene = info.gene.clone();
    fields.impact = Some(info.impact.clone());
    fields.impact_domain = Some(info.impact_domain.clone());
    fields.interpretation = Some(info.interpretation.clone());
    fields.action_notes = Some(info.action_notes.clone());

    let Some(copies) = count_effect_copies(variant, info) else {
        return fields;
    };

    if let Some(by_copies) = &info.marker_by_effect_copies {
        if let Some(marker) = by_copies.get(&copies) {
            if !marker.is_empty() {
                fields.marker = Some(marker.clone());
            }
        }
        return fields;
    }

    let Some(marker) = &info.marker else {
        return fields;
    };
    let marker_on = info.marker_on.as_deref().unwrap_or("any");
    let qualifies = (marker_on == "any" && copies >= 1) || (marker_on == "hom" && copies >= 2);
    if qualifies {
        fields.marker = Some(marker.clone());
    }
    fields
}

/// Parse every data line in `lines`, skipping headers/blanks/unparseable.
pub fn iter_parsed<I, S>(lines: I) -> Vec<ParsedVariant>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for line in lines {
        if let Some(parsed) = parse_vcf_line(line.as_ref()) {
            out.push(parsed);
        }
    }
    out
}
