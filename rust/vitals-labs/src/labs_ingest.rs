//! Batch ingest of a vision-extracted lab document: keep raw, dedupe, add rows.

use jiff::civil::Date;
use serde_json::Value;

use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{format_date, today_local};

use crate::labs_catalog::marker_for_unit;
use crate::labs_logic::{normalize_marker, parse_date_value, parse_num_value};
use crate::labs_results::add_result_inner;
use crate::labs_types::{IngestSummary, NewLabResult};

async fn result_exists(
    conn: &mut Conn,
    on_date: Date,
    marker: &str,
    value: f64,
) -> CoreResult<bool> {
    let row = conn
        .query_one(
            "SELECT id FROM lab_results WHERE date = ? AND marker = ? AND ABS(value - ?) < 1e-6 LIMIT 1",
            vec![SqlVal::Date(on_date), marker.into(), SqlVal::Float(value)],
        )
        .await?;
    Ok(row.is_some())
}

/// Persist an extracted document: keep it raw, then create a result row per
/// marker (deduping identical `(date, marker, value)`).
pub async fn ingest_extracted(
    conn: &mut Conn,
    extracted: &Value,
    file_key: Option<&str>,
    override_conflict: bool,
) -> CoreResult<IngestSummary> {
    let on_date = parse_date_value(extracted.get("date")).unwrap_or_else(today_local);
    let lab_name = extracted
        .get("lab_name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let external_id = match file_key {
        Some(k) => k.to_string(),
        None => format!(
            "lab:{}:{}",
            format_date(on_date),
            lab_name.as_deref().unwrap_or("?")
        ),
    };
    let raw_row = raw_payload_service::upsert_raw_payload(
        conn,
        "labs",
        "lab_parser",
        &external_id,
        extracted.clone(),
    )
    .await?;
    let raw_id = raw_row.int("id");

    let mut created = 0usize;
    let mut skipped = 0usize;
    let mut results = Vec::new();
    let items = extracted
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for item in items {
        let Some(obj) = item.as_object() else {
            skipped += 1;
            continue;
        };
        let raw_marker = obj
            .get("marker")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let Some(value) = parse_num_value(obj.get("value")) else {
            skipped += 1;
            continue;
        };
        if raw_marker.is_empty() {
            skipped += 1;
            continue;
        }
        let unit = obj
            .get("unit")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let normalized = normalize_marker(&raw_marker);
        let canonical = marker_for_unit(conn, &normalized, unit.as_deref()).await?;
        if result_exists(conn, on_date, &canonical, value).await? {
            skipped += 1;
            continue;
        }
        let row = add_result_inner(
            conn,
            NewLabResult {
                date: on_date,
                marker: canonical,
                value,
                unit,
                ref_low: parse_num_value(obj.get("ref_low")),
                ref_high: parse_num_value(obj.get("ref_high")),
                lab_name: lab_name.clone(),
                note: None,
                source: "lab_parser".to_string(),
                raw_payload_id: raw_id,
                override_conflict,
            },
            false,
        )
        .await;
        match row {
            Ok(r) => {
                results.push(r);
                created += 1;
            }
            Err(CoreError::Validation(e)) => {
                tracing::warn!(error = %e, "Skipping unusable extracted marker");
                skipped += 1;
            }
            Err(e) => return Err(e),
        }
    }
    if created > 0 {
        conflict_engine::reconcile(conn, "labs").await?;
    }
    if let Some(id) = raw_id {
        raw_payload_service::mark_processed(conn, id).await?;
    }
    Ok(IngestSummary {
        created,
        skipped,
        results,
    })
}
