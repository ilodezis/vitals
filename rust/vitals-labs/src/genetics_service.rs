//! Genetics reference service. Ported from `vitals/services/genetics_service.py`.

use serde_json::{json, Value};
use std::collections::HashMap;
use vitals_core::db::{Conn, SqlVal};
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

/// Collect everything needed by the Genetics dashboard in one round-trip.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    let variants = list_variants(conn).await?;
    let mut items = Vec::new();
    for v in &variants {
        let has_risk = v.marker.as_deref().map(|m| !m.is_empty()).unwrap_or(false);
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
