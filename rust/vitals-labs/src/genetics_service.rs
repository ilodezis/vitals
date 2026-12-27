//! Genetics reference service. Ported from `vitals/services/genetics_service.py`.

use serde_json::{json, Value};
use std::collections::HashMap;
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::db_now;

pub use crate::genetics_import::{
    import_vcf, import_vcf_with_cap, reparse_raw_vcfs, snp_catalog_json, store_raw_vcf,
};
pub use crate::genetics_types::{NewGeneticVariant, ReparseStats, UpsertVariant, VcfImportResult};
use crate::models::{genetic_variant_from_row, GeneticVariant};

/// How many parsed VCF rows one import keeps in the data lake.
pub const MAX_RAW_VARIANTS: usize = 50_000;

async fn get_variant(conn: &mut Conn, id: i64) -> CoreResult<Option<GeneticVariant>> {
    let row = conn
        .query_one(
            "SELECT * FROM genetic_variants WHERE id = ?",
            vitals_core::params![id],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(genetic_variant_from_row(&r)?)),
        None => Ok(None),
    }
}

pub async fn list_variants(conn: &mut Conn) -> CoreResult<Vec<GeneticVariant>> {
    let rows = conn
        .query_all("SELECT * FROM genetic_variants ORDER BY gene", vec![])
        .await?;
    rows.iter().map(genetic_variant_from_row).collect()
}

/// Browse variants filtered by gene and/or rsid (case-insensitive), ordered by
/// `(gene, rsid)` — the MCP/catalog query shape.
pub async fn list_variants_filtered(
    conn: &mut Conn,
    gene: Option<&str>,
    rsid: Option<&str>,
    limit: i64,
) -> CoreResult<Vec<GeneticVariant>> {
    let mut sql = String::from("SELECT * FROM genetic_variants");
    let mut wheres: Vec<String> = Vec::new();
    let mut params: Vec<SqlVal> = Vec::new();
    if let Some(gene) = gene {
        wheres.push("LOWER(gene) = ?".to_string());
        params.push(gene.trim().to_lowercase().into());
    }
    if let Some(rsid) = rsid {
        wheres.push("LOWER(rsid) = ?".to_string());
        params.push(rsid.trim().to_lowercase().into());
    }
    if !wheres.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&wheres.join(" AND "));
    }
    sql.push_str(" ORDER BY gene, rsid LIMIT ?");
    params.push(SqlVal::Int(limit));
    let rows = conn.query_all(&sql, params).await?;
    rows.iter().map(genetic_variant_from_row).collect()
}

pub async fn add_variant(conn: &mut Conn, input: NewGeneticVariant) -> CoreResult<GeneticVariant> {
    let now = db_now();
    let rsid = input
        .rsid
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let id = conn
        .insert(
            "INSERT INTO genetic_variants (domain, source, gene, rsid, genotype, marker, impact, impact_domain, interpretation, action_notes, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "genetics".into(),
                input.source.into(),
                input.gene.into(),
                SqlVal::text_opt(rsid),
                SqlVal::text_opt(input.genotype),
                SqlVal::text_opt(input.marker),
                SqlVal::text_opt(input.impact),
                SqlVal::text_opt(input.impact_domain),
                SqlVal::text_opt(input.interpretation),
                SqlVal::text_opt(input.action_notes),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    get_variant(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("created genetic variant not found".to_string()))
}

pub(crate) async fn load_existing_by_rsid(
    conn: &mut Conn,
    rsids: &[String],
) -> CoreResult<HashMap<String, GeneticVariant>> {
    let mut map = HashMap::new();
    if rsids.is_empty() {
        return Ok(map);
    }
    for chunk in rsids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!("SELECT * FROM genetic_variants WHERE LOWER(rsid) IN ({placeholders})");
        let params: Vec<SqlVal> = chunk.iter().map(|r| SqlVal::from(r.as_str())).collect();
        let rows = conn.query_all(&sql, params).await?;
        for row in &rows {
            let v = genetic_variant_from_row(row)?;
            if let Some(rsid) = &v.rsid {
                map.insert(rsid.to_ascii_lowercase(), v);
            }
        }
    }
    Ok(map)
}

pub(crate) async fn upsert_with_known(
    conn: &mut Conn,
    input: UpsertVariant,
    existing: &mut HashMap<String, GeneticVariant>,
) -> CoreResult<GeneticVariant> {
    let normalized_rsid = input.rsid.trim().to_ascii_lowercase();
    let Some(mut current) = existing.get(&normalized_rsid).cloned() else {
        let created = add_variant(
            conn,
            NewGeneticVariant {
                gene: input.gene,
                rsid: Some(normalized_rsid.clone()),
                genotype: input.genotype,
                marker: input.marker,
                impact: input.impact,
                impact_domain: input.impact_domain,
                interpretation: input.interpretation,
                action_notes: input.action_notes,
                source: input.source,
            },
        )
        .await?;
        existing.insert(normalized_rsid, created.clone());
        return Ok(created);
    };
    current.rsid = Some(normalized_rsid.clone());
    current.gene = input.gene;
    current.genotype = input.genotype;
    if input.replace_marker || input.marker.is_some() {
        current.marker = input.marker;
    }
    if let Some(v) = input.impact {
        current.impact = Some(v);
    }
    if let Some(v) = input.impact_domain {
        current.impact_domain = Some(v);
    }
    if let Some(v) = input.interpretation {
        current.interpretation = Some(v);
    }
    if let Some(v) = input.action_notes {
        current.action_notes = Some(v);
    }
    current.source = input.source;
    let now = db_now();
    conn.execute(
        "UPDATE genetic_variants SET rsid = ?, gene = ?, genotype = ?, marker = ?, impact = ?, impact_domain = ?, interpretation = ?, action_notes = ?, source = ?, updated_at = ? WHERE id = ?",
        vec![
            SqlVal::text_opt(current.rsid.clone()),
            current.gene.clone().into(),
            SqlVal::text_opt(current.genotype.clone()),
            SqlVal::text_opt(current.marker.clone()),
            SqlVal::text_opt(current.impact.clone()),
            SqlVal::text_opt(current.impact_domain.clone()),
            SqlVal::text_opt(current.interpretation.clone()),
            SqlVal::text_opt(current.action_notes.clone()),
            current.source.clone().into(),
            SqlVal::DateTime(now),
            SqlVal::Int(current.id),
        ],
    )
    .await?;
    current.updated_at = Some(now);
    existing.insert(normalized_rsid, current.clone());
    Ok(current)
}

/// Insert or update a variant keyed by rsid (case-insensitive). When
/// `replace_marker` is true an authoritative re-interpretation producing
/// `marker=None` clears any stale marker; other fields are only overwritten
/// when Some.
pub async fn upsert_by_rsid(conn: &mut Conn, input: UpsertVariant) -> CoreResult<GeneticVariant> {
    let normalized_rsid = input.rsid.trim().to_ascii_lowercase();
    let existing = conn
        .query_one(
            "SELECT * FROM genetic_variants WHERE LOWER(rsid) = ?",
            vitals_core::params![normalized_rsid.as_str()],
        )
        .await?;
    let mut map = HashMap::new();
    if let Some(row) = existing {
        map.insert(normalized_rsid, genetic_variant_from_row(&row)?);
    }
    upsert_with_known(conn, input, &mut map).await
}

pub async fn delete_variant(conn: &mut Conn, variant_id: i64) -> CoreResult<bool> {
    let Some(_row) = get_variant(conn, variant_id).await? else {
        return Ok(false);
    };
    conn.execute(
        "DELETE FROM genetic_variants WHERE id = ?",
        vitals_core::params![variant_id],
    )
    .await?;
    Ok(true)
}

/// Conflict-engine resolver: variants as match items (marker slugs).
pub async fn resolve_variants(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let rows = conn
        .query_all("SELECT * FROM genetic_variants", vec![])
        .await?;
    let mut items = Vec::new();
    for row in rows {
        let v = genetic_variant_from_row(&row)?;
        if let Some(marker) = v.marker {
            if marker.is_empty() {
                continue;
            }
            items.push(json!({
                "marker": marker,
                "gene": v.gene,
                "genotype": v.genotype,
            }));
        }
    }
    Ok(items)
}

/// Collect everything needed by the Genetics dashboard in one round-trip,
/// including explicit cross-domain links from `conflict_rules`, active
/// `supplements`, and latest `lab_results`.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    collect_with_disabled(conn, &std::collections::HashSet::new()).await
}

/// Same as [`collect`], skipping explicit links pointing at disabled modules.
pub async fn collect_with_disabled(
    conn: &mut Conn,
    disabled_domains: &std::collections::HashSet<String>,
) -> CoreResult<Value> {
    let variants = list_variants(conn).await?;
    let has_any_marker = variants
        .iter()
        .any(|v| v.marker.as_deref().is_some_and(|m| !m.is_empty()));

    let mut rules: Vec<(String, Value, String, Value, String, String)> = Vec::new();
    let mut active_supps: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut latest_labs: std::collections::HashMap<String, crate::models::LabResult> =
        std::collections::HashMap::new();

    if has_any_marker {
        let rule_rows = conn
            .query_all(
                "SELECT domain_a, condition_a, domain_b, condition_b, severity, message \
                 FROM conflict_rules WHERE active = ? \
                 AND (domain_a = 'genetics' OR domain_b = 'genetics')",
                vitals_core::params![true],
            )
            .await?;
        for r in rule_rows {
            let (Some(da), Some(ca), Some(db), Some(cb)) = (
                r.opt_str("domain_a"),
                r.opt_json("condition_a"),
                r.opt_str("domain_b"),
                r.opt_json("condition_b"),
            ) else {
                continue;
            };
            rules.push((
                da,
                ca,
                db,
                cb,
                r.str("severity").unwrap_or_else(|| "info".to_string()),
                r.str("message").unwrap_or_default(),
            ));
        }

        if !disabled_domains.contains("supplements") {
            let supp_rows = conn
                .query_all(
                    "SELECT name, \"key\" FROM supplements WHERE active = ?",
                    vitals_core::params![true],
                )
                .await?;
            for r in supp_rows {
                if let (Some(name), Some(key)) = (r.opt_str("name"), r.opt_str("key")) {
                    if !key.is_empty() {
                        active_supps.insert(key.to_lowercase(), name);
                    }
                }
            }
        }

        if !disabled_domains.contains("labs") {
            let grouping = crate::labs_results::grouping(conn).await?;
            for item in grouping.items {
                latest_labs.insert(
                    crate::labs_logic::normalize_marker(&item.result.marker),
                    item.result,
                );
            }
        }
    }

    let mut items = Vec::new();
    for v in &variants {
        let marker_opt = v.marker.as_deref().filter(|m| !m.is_empty());
        let has_risk = marker_opt.is_some();
        let mut related: Vec<Value> = Vec::new();
        let mut seen: std::collections::HashSet<(String, String, String)> =
            std::collections::HashSet::new();

        if let Some(marker) = marker_opt {
            for (da, ca, db, cb, severity, message) in &rules {
                let (gen_cond, other_domain, other_cond) = if da == "genetics" {
                    (ca, db.as_str(), cb)
                } else if db == "genetics" {
                    (cb, da.as_str(), ca)
                } else {
                    continue;
                };
                if gen_cond.get("marker").and_then(Value::as_str) != Some(marker) {
                    continue;
                }
                if disabled_domains.contains(other_domain) {
                    continue;
                }
                match other_domain {
                    "supplements" => {
                        let key = other_cond
                            .get("key")
                            .and_then(Value::as_str)
                            .map(|s| s.to_lowercase());
                        if let Some(name) = key.and_then(|k| active_supps.get(&k)) {
                            let dedupe = ("supplement".to_string(), name.clone(), message.clone());
                            if seen.insert(dedupe) {
                                related.push(json!({
                                    "kind": "supplement",
                                    "label": name,
                                    "detail": message,
                                    "severity": severity,
                                    "screen": "supplements",
                                    "dateIso": Value::Null,
                                }));
                            }
                        }
                    }
                    "labs" => {
                        let lab_marker = other_cond.get("marker").and_then(Value::as_str);
                        if let Some(lm) = lab_marker {
                            let norm = crate::labs_logic::normalize_marker(lm);
                            if let Some(res) = latest_labs.get(&norm) {
                                let unit = res.unit.as_deref().unwrap_or("");
                                let val_txt = crate::labs_logic::format_general(res.value);
                                let detail = if unit.is_empty() {
                                    val_txt
                                } else {
                                    format!("{val_txt} {unit}")
                                };
                                let dedupe =
                                    ("lab".to_string(), res.marker.clone(), detail.clone());
                                if seen.insert(dedupe) {
                                    related.push(json!({
                                        "kind": "lab",
                                        "label": res.marker,
                                        "detail": detail,
                                        "severity": severity,
                                        "screen": "labs",
                                        "dateIso": vitals_core::timeutils::format_date(res.date),
                                    }));
                                }
                            }
                        }
                    }
                    other if !message.is_empty() => {
                        let dedupe = ("rule".to_string(), other.to_string(), message.clone());
                        if seen.insert(dedupe) {
                            related.push(json!({
                                "kind": "rule",
                                "label": other,
                                "detail": message,
                                "severity": severity,
                                "screen": Value::Null,
                                "dateIso": Value::Null,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }

        items.push(json!({
            "id": v.id,
            "gene": v.gene,
            "rsid": v.rsid,
            "genotype": v.genotype,
            "gt": v.genotype,
            "marker": v.marker,
            "impact": v.impact,
            "impactDomain": v.impact_domain,
            "dom": v.impact_domain.clone().unwrap_or_else(|| "health".to_string()),
            "interpretation": v.interpretation,
            "interp": v.interpretation,
            "actionNotes": v.action_notes,
            "action": v.action_notes,
            "source": v.source,
            "hasRisk": has_risk,
            "related": related,
        }));
    }
    let count = items.len();
    Ok(json!({
        "variants": items,
        "count": count,
        "empty": count == 0,
    }))
}

/// Grouping summary by gene, impact domain and impact label.
pub async fn summary(conn: &mut Conn) -> CoreResult<Value> {
    use std::collections::BTreeMap;
    let variants = list_variants(conn).await?;
    let catalog = crate::genetics_vcf::load_snp_catalog();
    let mut by_gene: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_domain: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_impact: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_category: BTreeMap<String, usize> = BTreeMap::new();
    let mut with_risk = 0usize;
    for v in &variants {
        *by_gene.entry(v.gene.clone()).or_default() += 1;
        if let Some(domain) = &v.impact_domain {
            *by_domain.entry(domain.clone()).or_default() += 1;
        }
        if let Some(impact) = &v.impact {
            *by_impact.entry(impact.clone()).or_default() += 1;
        }
        if let Some(rsid) = &v.rsid {
            if let Some(info) = catalog.get(&rsid.to_lowercase()) {
                *by_category.entry(info.category.clone()).or_default() += 1;
            }
        }
        if v.marker.as_deref().map(|m| !m.is_empty()).unwrap_or(false) {
            with_risk += 1;
        }
    }
    Ok(json!({
        "total": variants.len(),
        "withRisk": with_risk,
        "byGene": by_gene,
        "byDomain": by_domain,
        "byImpact": by_impact,
        "byCategory": by_category,
    }))
}

/// Browse the curated SNP catalog with optional gene/category/domain filters;
/// each entry includes its `rsid`.
pub fn catalog_browse(
    gene: Option<&str>,
    category: Option<&str>,
    impact_domain: Option<&str>,
) -> Vec<Value> {
    let catalog = crate::genetics_vcf::load_snp_catalog();
    let mut out = Vec::new();
    for (rsid, info) in catalog {
        if let Some(g) = gene {
            if !info.gene.eq_ignore_ascii_case(g.trim()) {
                continue;
            }
        }
        if let Some(c) = category {
            if !info.category.eq_ignore_ascii_case(c.trim()) {
                continue;
            }
        }
        if let Some(d) = impact_domain {
            if !info.impact_domain.eq_ignore_ascii_case(d.trim()) {
                continue;
            }
        }
        let mut value = info.to_json();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("rsid".to_string(), json!(rsid));
        }
        out.push(value);
    }
    out
}
