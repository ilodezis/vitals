//! Vision extraction hook + raw-payload upload / confirm / reject flow.

use jiff::civil::Date;
use serde_json::Value;

use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::errors::CoreResult;
use vitals_core::i18n;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{format_date, today_local};

use crate::labs_data::EXTRACT_SYSTEM;
use crate::labs_logic::{normalize_extracted, parse_date_value};
use crate::labs_results::add_result_inner;
use crate::labs_types::{
    ConfirmResult, LabLlmClient, LabPreview, MarkerLike, NewLabResult, UploadParseResult,
};
use crate::models::LabResult;
use crate::vision_support;

/// Send pre-rendered document image URLs to the vision client with the lab
/// extraction system prompt.
pub async fn extract_with_urls<L: LabLlmClient + ?Sized>(
    llm: &L,
    image_urls: Vec<String>,
) -> CoreResult<Value> {
    llm.extract_json(
        "Extract all lab markers from this report.",
        EXTRACT_SYSTEM,
        image_urls,
    )
    .await
}

/// Send the document to a vision model and return the parsed structured dict.
pub async fn extract_from_file<L: LabLlmClient + ?Sized>(
    file_bytes: &[u8],
    llm: &L,
    content_type: &str,
    filename: Option<&str>,
) -> CoreResult<Value> {
    let image_urls = vision_support::file_to_image_urls(file_bytes, content_type, filename).await?;
    extract_with_urls(llm, image_urls).await
}

/// Store one extraction in `raw_payloads` under `file_key` and shape the upload
/// preview response (or the unreadable/truncated failure shape).
pub async fn parse_upload(
    conn: &mut Conn,
    extracted: Value,
    file_key: &str,
) -> CoreResult<UploadParseResult> {
    let raw_row = raw_payload_service::upsert_raw_payload(
        conn,
        "labs",
        "lab_parser",
        file_key,
        extracted.clone(),
    )
    .await?;
    let raw_id = raw_row.int("id");
    if extracted.get("_unparsed").is_some() {
        return Ok(UploadParseResult {
            ok: false,
            reason: Some("unreadable".to_string()),
            message: Some(i18n::t("labs.upload_unreadable", &[])),
            lab: None,
        });
    }
    let rows = normalize_extracted(&extracted);
    let lab_date = parse_date_value(extracted.get("date"))
        .map(format_date)
        .unwrap_or_else(|| format_date(today_local()));
    let lab_name = extracted
        .get("lab_name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok(UploadParseResult {
        ok: true,
        reason: None,
        message: None,
        lab: Some(LabPreview {
            date: lab_date,
            lab_name,
            file_key: Some(file_key.to_string()),
            raw_payload_id: raw_id,
            markers: rows,
        }),
    })
}

/// Full upload flow: call the vision model, then store the raw extraction and
/// return the upload preview (or unreadable shape).
///
/// Callers must NOT hold an open DB transaction when calling this helper
/// because it performs network I/O against the vision model first. Prefer
/// calling `extract_from_file` before acquiring a transaction and then
/// `parse_upload` inside the transaction.
pub async fn parse_upload_with_vision<L: LabLlmClient + ?Sized>(
    conn: &mut Conn,
    file_bytes: &[u8],
    llm: &L,
    content_type: &str,
    filename: Option<&str>,
    file_key: &str,
) -> CoreResult<UploadParseResult> {
    let extracted = extract_from_file(file_bytes, llm, content_type, filename).await?;
    parse_upload(conn, extracted, file_key).await
}

/// Record that the owner discarded an upload preview (labs domain convenience).
pub async fn reject_upload(conn: &mut Conn, raw_payload_id: i64) -> CoreResult<bool> {
    raw_payload_service::reject_upload(conn, raw_payload_id, "labs").await
}

/// Persist owner-edited preview rows, marking the raw payload processed.
pub async fn confirm_extracted<M: MarkerLike>(
    conn: &mut Conn,
    on_date: Date,
    markers: &[M],
    lab_name: Option<&str>,
    raw_payload_id: Option<i64>,
    override_conflict: bool,
) -> CoreResult<Vec<LabResult>> {
    let mut created = Vec::new();
    for item in markers {
        let marker = item.marker_text().unwrap_or_default().trim().to_string();
        let Some(value) = item.value_num() else {
            continue;
        };
        if marker.is_empty() {
            continue;
        }
        let row = add_result_inner(
            conn,
            NewLabResult {
                date: on_date,
                marker,
                value,
                unit: item.unit_text(),
                ref_low: item.ref_low_num(),
                ref_high: item.ref_high_num(),
                lab_name: lab_name.map(|s| s.to_string()),
                note: None,
                source: "lab_parser".to_string(),
                raw_payload_id,
                override_conflict,
            },
            false,
        )
        .await?;
        created.push(row);
    }
    if !created.is_empty() {
        conflict_engine::reconcile(conn, "labs").await?;
    }
    if let Some(raw_payload_id) = raw_payload_id {
        let exists = conn
            .query_one(
                "SELECT id FROM raw_payloads WHERE id = ?",
                vitals_core::params![raw_payload_id],
            )
            .await?;
        if exists.is_some() {
            raw_payload_service::mark_processed(conn, raw_payload_id).await?;
        }
    }
    Ok(created)
}

/// Service-level confirm flow: confirms edited rows then refreshes alerts.
pub async fn confirm_upload<M: MarkerLike>(
    conn: &mut Conn,
    on_date: Date,
    markers: &[M],
    lab_name: Option<&str>,
    raw_payload_id: Option<i64>,
    override_conflict: bool,
) -> CoreResult<ConfirmResult> {
    let created = confirm_extracted(
        conn,
        on_date,
        markers,
        lab_name,
        raw_payload_id,
        override_conflict,
    )
    .await?;
    crate::labs_alerts::refresh_alerts(conn, None, None, None).await?;
    Ok(ConfirmResult {
        ok: true,
        created: created.len(),
    })
}
