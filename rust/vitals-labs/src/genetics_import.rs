//! Raw VCF snapshot storage, re-parse, and VCF upload import flow.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, Cursor};
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::raw_payload_service;

use crate::genetics_service::{load_existing_by_rsid, upsert_with_known, MAX_RAW_VARIANTS};
use crate::genetics_types::{ReparseStats, UpsertVariant, VcfImportResult};
use crate::genetics_vcf::{
    interpret, load_snp_catalog, parse_vcf_line, vcf_line_rsid, ParsedVariant,
};

fn py_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn raw_vcf_external_id(
    filename: Option<&str>,
    variants: &[Vec<String>],
    truncated: bool,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(if truncated { b"1" } else { b"0" });
    for row in variants {
        for col in row {
            hasher.update(col.as_bytes());
            hasher.update(b"\t");
        }
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let short_hash: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    let base: String = match filename {
        Some(name) if !name.is_empty() => name.chars().take(115).collect(),
        _ => "vcf".to_string(),
    };
    format!("{base}:{short_hash}")
}

/// Keep the parsed rows of an imported VCF in `raw_payloads`. Each variant is
/// stored as `[rsid, ref, alt, genotype]`.
pub async fn store_raw_vcf(
    conn: &mut Conn,
    filename: Option<&str>,
    variants: &[Vec<String>],
    truncated: bool,
) -> CoreResult<()> {
    let external_id = raw_vcf_external_id(filename, variants, truncated);
    let payload = json!({
        "filename": filename,
        "truncated": truncated,
        "variants": variants,
    });
    raw_payload_service::upsert_raw_payload(conn, "genetics", "vcf_import", &external_id, payload)
        .await?;
    Ok(())
}

/// Re-interpret every stored VCF snapshot in `raw_payloads` against the
/// current SNP catalog without requiring a file re-upload.
pub async fn reparse_raw_vcfs(conn: &mut Conn, only_interpreted: bool) -> CoreResult<ReparseStats> {
    let rows = conn
        .query_all(
            "SELECT * FROM raw_payloads WHERE domain = ? AND source = ?",
            vitals_core::params!["genetics", "vcf_import"],
        )
        .await?;
    let catalog = load_snp_catalog();
    let mut pending = Vec::new();
    let mut rsids = Vec::new();
    for row in &rows {
        let Some(payload) = row.json("payload") else {
            continue;
        };
        let Some(variants) = payload.get("variants").and_then(|v| v.as_array()) else {
            continue;
        };
        for entry in variants {
            let Some(items) = entry.as_array() else {
                continue;
            };
            if items.len() < 4 {
                continue;
            }
            let rsid = py_text(&items[0]).trim().to_ascii_lowercase();
            if !catalog.contains_key(&rsid) {
                continue;
            }
            let variant = ParsedVariant {
                rsid: rsid.clone(),
                ref_allele: py_text(&items[1]).trim().to_uppercase(),
                alt: py_text(&items[2]).trim().to_uppercase(),
                genotype: py_text(&items[3]).trim().to_uppercase(),
            };
            let fields = interpret(&variant);
            if only_interpreted && fields.marker.is_none() {
                continue;
            }
            rsids.push(rsid);
            pending.push(fields);
        }
    }
    let mut existing = load_existing_by_rsid(conn, &rsids).await?;
    let mut imported = 0usize;
    let mut markers = 0usize;
    for fields in pending {
        let has_marker = fields
            .marker
            .as_deref()
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        upsert_with_known(
            conn,
            UpsertVariant::from_interpreted(&fields, "vcf_import", true),
            &mut existing,
        )
        .await?;
        imported += 1;
        if has_marker {
            markers += 1;
        }
    }
    Ok(ReparseStats {
        files: rows.len(),
        imported,
        markers,
    })
}

/// Stream-parse a VCF from any `BufRead` source and import catalog SNPs with a
/// single batched pre-load of existing rows.
pub async fn import_vcf_reader<R: BufRead>(
    conn: &mut Conn,
    filename: Option<&str>,
    mut reader: R,
    only_interpreted: bool,
    max_raw_variants: usize,
) -> CoreResult<VcfImportResult> {
    let catalog = load_snp_catalog();
    let mut line = String::new();
    let mut raw_variants: Vec<Vec<String>> = Vec::new();
    let mut truncated = false;
    let mut pending = Vec::new();
    let mut rsids = Vec::new();

    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| CoreError::Validation(format!("failed to read VCF stream: {e}")))?;
        if read == 0 {
            break;
        }
        let Some(rsid_raw) = vcf_line_rsid(&line) else {
            continue;
        };
        let rsid_lower = rsid_raw.to_ascii_lowercase();
        let in_catalog = catalog.contains_key(&rsid_lower);
        let need_raw = raw_variants.len() < max_raw_variants;
        if !in_catalog && !need_raw {
            truncated = true;
            continue;
        }
        let Some(variant) = parse_vcf_line(&line) else {
            continue;
        };
        if need_raw {
            raw_variants.push(vec![
                variant.rsid.clone(),
                variant.ref_allele.clone(),
                variant.alt.clone(),
                variant.genotype.clone(),
            ]);
        } else {
            truncated = true;
        }
        if !in_catalog {
            continue;
        }
        let fields = interpret(&variant);
        if only_interpreted && fields.marker.is_none() {
            continue;
        }
        rsids.push(variant.rsid);
        pending.push(fields);
    }

    let mut existing = load_existing_by_rsid(conn, &rsids).await?;
    let mut imported = 0usize;
    let mut markers = 0usize;
    for fields in pending {
        let has_marker = fields
            .marker
            .as_deref()
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        upsert_with_known(
            conn,
            UpsertVariant::from_interpreted(&fields, "vcf_import", true),
            &mut existing,
        )
        .await?;
        imported += 1;
        if has_marker {
            markers += 1;
        }
    }
    if !raw_variants.is_empty() {
        store_raw_vcf(conn, filename, &raw_variants, truncated).await?;
    }
    Ok(VcfImportResult {
        ok: true,
        imported,
        markers,
        truncated,
    })
}

/// Parse and import a VCF document (web upload flow) with a configurable cap
/// for the raw snapshot (tests use cap 1; production uses MAX_RAW_VARIANTS).
pub async fn import_vcf_with_cap(
    conn: &mut Conn,
    filename: Option<&str>,
    content: &str,
    only_interpreted: bool,
    max_raw_variants: usize,
) -> CoreResult<VcfImportResult> {
    import_vcf_reader(
        conn,
        filename,
        Cursor::new(content.as_bytes()),
        only_interpreted,
        max_raw_variants,
    )
    .await
}

/// Parse and import a VCF document with the production raw-variant cap.
pub async fn import_vcf(
    conn: &mut Conn,
    filename: Option<&str>,
    content: &str,
    only_interpreted: bool,
) -> CoreResult<VcfImportResult> {
    import_vcf_with_cap(conn, filename, content, only_interpreted, MAX_RAW_VARIANTS).await
}

/// Re-export parser helper for callers that only need one line.
pub fn parse_line(line: &str) -> Option<ParsedVariant> {
    parse_vcf_line(line)
}

/// Catalog browse payload: all curated SNP entries keyed by rsID.
pub fn snp_catalog_json() -> Value {
    let catalog = load_snp_catalog();
    let mut map = Map::new();
    for (rsid, info) in catalog {
        map.insert(rsid.clone(), info.to_json());
    }
    json!({
        "count": catalog.len(),
        "snps": Value::Object(map),
    })
}
