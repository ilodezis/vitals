//! Unified medical document vision extraction: classifies uploads into
//! lab reports, clinical medical records, or mixed documents, persists raw
//! payloads under `(domain="medical", source="doc_parser")`, enriches lab
//! previews against the marker catalog, and checks for duplicates.

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::enums::{is_valid, Domain, Source, DOMAINS, MEDICAL_RECORD_KINDS};
use vitals_core::errors::CoreResult;
use vitals_core::i18n;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{format_date, parse_date, today_local};

use crate::labs_catalog::{marker_for_unit, markers_map};
use crate::labs_logic::{lab_flag, normalize_extracted, normalize_marker, units_compatible};
use crate::labs_types::{LabLlmClient, MarkerLike};
use crate::records_types::{
    MAX_CLINIC_CHARS, MAX_DOCTOR_CHARS, MAX_SPECIALTY_CHARS, MAX_TITLE_CHARS,
};
use crate::vision_support;

pub const UNIFIED_EXTRACT_SYSTEM: &str = "\
You are a medical document parser. Classify the provided document images and extract structured data. \
Respond ONLY with valid JSON matching this schema: \
{\"doc_type\": \"labs\" | \"record\" | \"mixed\", \
\"lab\": {\"date\": \"YYYY-MM-DD\" | null, \"lab_name\": string | null, \
\"results\": [{\"marker\": string, \"value\": number, \"unit\": string | null, \"ref_low\": number | null, \"ref_high\": number | null}]} | null, \
\"record\": {\"date\": \"YYYY-MM-DD\" | null, \
\"kind\": \"consultation\" | \"imaging\" | \"prescription\" | \"discharge\" | \"certificate\" | \"other\", \
\"title\": string, \"specialty\": string | null, \"doctor\": string | null, \"clinic\": string | null, \
\"summary\": string | null, \"findings\": string | null, \"recommendations\": string | null, \"body\": string | null, \
\"follow_up_date\": \"YYYY-MM-DD\" | null, \
\"follow_ups\": [{\"title\": string, \"date\": \"YYYY-MM-DD\" | null, \"domain\": string | null}]} | null}. \
Use \"labs\" for quantitative lab panels only, \"record\" for consultations, imaging reports, prescriptions, discharges, or certificates, \
and \"mixed\" when the document contains both quantitative lab results and clinical notes. \
Keep the original document language for text fields and marker names, but always use the exact English enum values for doc_type and record.kind. \
Use collection date for lab.date and visit or document date for record.date. Numbers in lab.results must be plain numbers (no ranges or comparators in value). \
Put actionable recommended next steps (retests, follow-up visits, imaging) into record.follow_ups with domain \"labs\", \"medical\", or \"timeline\". \
If a field is unknown use null.";

/// Optional caller hint steering unified document extraction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractHint {
    #[default]
    Auto,
    Labs,
    Record,
}

impl ExtractHint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Labs => "labs",
            Self::Record => "record",
        }
    }

    pub fn from_str_opt(value: Option<&str>) -> Self {
        match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("labs") => Self::Labs,
            Some("record") => Self::Record,
            _ => Self::Auto,
        }
    }
}

/// Classification produced by unified document extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocType {
    Labs,
    Record,
    Mixed,
}

impl DocType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Labs => "labs",
            Self::Record => "record",
            Self::Mixed => "mixed",
        }
    }
}

/// Enriched lab marker row returned in an upload preview.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnrichedLabRow {
    pub marker: String,
    pub value: f64,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub flag: Option<String>,
    pub matched_catalog: bool,
    pub duplicate: bool,
}

impl MarkerLike for EnrichedLabRow {
    fn marker_text(&self) -> Option<String> {
        Some(self.marker.clone())
    }
    fn value_num(&self) -> Option<f64> {
        Some(self.value)
    }
    fn unit_text(&self) -> Option<String> {
        self.unit.clone()
    }
    fn ref_low_num(&self) -> Option<f64> {
        self.ref_low
    }
    fn ref_high_num(&self) -> Option<f64> {
        self.ref_high
    }
}

/// Extracted lab section of a unified medical document preview.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtractedLabPreview {
    pub date: String,
    pub lab_name: Option<String>,
    pub markers: Vec<EnrichedLabRow>,
}

/// Suggested follow-up action extracted from clinical recommendations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractedFollowUp {
    pub title: String,
    pub date: Option<String>,
    pub domain: Option<String>,
}

/// Extracted clinical record section of a unified medical document preview.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractedRecordPreview {
    pub date: String,
    pub kind: String,
    pub title: String,
    pub specialty: Option<String>,
    pub doctor: Option<String>,
    pub clinic: Option<String>,
    pub summary: Option<String>,
    pub findings: Option<String>,
    pub recommendations: Option<String>,
    pub body: Option<String>,
    pub follow_up_date: Option<String>,
    pub follow_ups: Vec<ExtractedFollowUp>,
}

/// Unified preview returned after storing a vision extraction in `raw_payloads`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MedicalUploadPreview {
    pub ok: bool,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub raw_payload_id: Option<i64>,
    pub external_id: String,
    pub doc_type: Option<DocType>,
    pub lab: Option<ExtractedLabPreview>,
    pub record: Option<ExtractedRecordPreview>,
}

/// Build the user prompt string for a given [`ExtractHint`].
pub fn extract_user_prompt(hint: ExtractHint) -> &'static str {
    match hint {
        ExtractHint::Auto => {
            "Classify this medical document and extract all lab markers and/or clinical record details as JSON."
        }
        ExtractHint::Labs => {
            "This document is expected to be a lab report. Extract all lab markers, and include clinical record details with doc_type \"mixed\" if clinical notes are also present."
        }
        ExtractHint::Record => {
            "This document is expected to be a clinical medical record (consultation, imaging, prescription, discharge, or certificate). Extract all record details, and include lab results with doc_type \"mixed\" if quantitative lab markers are also present."
        }
    }
}

/// Send pre-rendered page image URLs to the vision model with the unified
/// medical document extraction prompt.
pub async fn extract_document_with_urls<L: LabLlmClient + ?Sized>(
    llm: &L,
    image_urls: Vec<String>,
    hint: ExtractHint,
) -> CoreResult<Value> {
    llm.extract_json(
        extract_user_prompt(hint),
        UNIFIED_EXTRACT_SYSTEM,
        image_urls,
    )
    .await
}

/// Convert an uploaded image or PDF into image URLs and run unified vision
/// extraction.
pub async fn extract_document_from_file<L: LabLlmClient + ?Sized>(
    file_bytes: &[u8],
    llm: &L,
    content_type: &str,
    filename: Option<&str>,
    hint: ExtractHint,
) -> CoreResult<Value> {
    let image_urls = vision_support::file_to_image_urls(file_bytes, content_type, filename).await?;
    extract_document_with_urls(llm, image_urls, hint).await
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn opt_trimmed_str(obj: &Value, key: &str, max_chars: Option<usize>) -> Option<String> {
    let raw = obj.get(key)?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(match max_chars {
        Some(limit) => truncate_chars(raw, limit),
        None => raw.to_string(),
    })
}

fn parse_safe_date(value: Option<&Value>) -> Option<Date> {
    let raw = value?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    parse_date(raw)
}

fn sanitize_record_kind(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()) {
        Some(ref candidate) if is_valid(MEDICAL_RECORD_KINDS, candidate) => candidate.clone(),
        _ => "other".to_string(),
    }
}

fn parse_follow_ups(rec: &Value) -> Vec<ExtractedFollowUp> {
    let Some(arr) = rec.get("follow_ups").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if !item.is_object() {
            continue;
        }
        let Some(title) = opt_trimmed_str(item, "title", Some(MAX_TITLE_CHARS)) else {
            continue;
        };
        let date = parse_safe_date(item.get("date")).map(format_date);
        let domain = item
            .get("domain")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|d| is_valid(DOMAINS, d));
        out.push(ExtractedFollowUp {
            title,
            date,
            domain,
        });
    }
    out
}

fn extract_record_preview(rec: &Value, top_level: &Value) -> ExtractedRecordPreview {
    let date = parse_safe_date(rec.get("date"))
        .or_else(|| parse_safe_date(top_level.get("date")))
        .unwrap_or_else(today_local);
    let kind = sanitize_record_kind(rec.get("kind").and_then(|v| v.as_str()));
    let title = opt_trimmed_str(rec, "title", Some(MAX_TITLE_CHARS)).unwrap_or_default();
    let specialty = opt_trimmed_str(rec, "specialty", Some(MAX_SPECIALTY_CHARS));
    let doctor = opt_trimmed_str(rec, "doctor", Some(MAX_DOCTOR_CHARS));
    let clinic = opt_trimmed_str(rec, "clinic", Some(MAX_CLINIC_CHARS));
    let summary = opt_trimmed_str(rec, "summary", None);
    let findings = opt_trimmed_str(rec, "findings", None);
    let recommendations = opt_trimmed_str(rec, "recommendations", None);
    let body = opt_trimmed_str(rec, "body", None);
    let follow_up_date = parse_safe_date(rec.get("follow_up_date")).map(format_date);
    let follow_ups = parse_follow_ups(rec);

    ExtractedRecordPreview {
        date: format_date(date),
        kind,
        title,
        specialty,
        doctor,
        clinic,
        summary,
        findings,
        recommendations,
        body,
        follow_up_date,
        follow_ups,
    }
}

fn record_has_content(preview: &ExtractedRecordPreview) -> bool {
    !preview.title.is_empty()
        || preview.specialty.is_some()
        || preview.doctor.is_some()
        || preview.clinic.is_some()
        || preview.summary.is_some()
        || preview.findings.is_some()
        || preview.recommendations.is_some()
        || preview.body.is_some()
        || preview.follow_up_date.is_some()
        || !preview.follow_ups.is_empty()
}

async fn lab_result_duplicate_exists(
    conn: &mut Conn,
    on_date: Date,
    canonical_marker: &str,
    value: f64,
) -> CoreResult<bool> {
    let row = conn
        .query_one(
            "SELECT id FROM lab_results \
             WHERE date = ? AND marker = ? AND ABS(value - ?) < 1e-6 LIMIT 1",
            vec![
                SqlVal::Date(on_date),
                canonical_marker.into(),
                SqlVal::Float(value),
            ],
        )
        .await?;
    Ok(row.is_some())
}

async fn build_lab_preview(
    conn: &mut Conn,
    lab_obj: &Value,
    top_level: &Value,
) -> CoreResult<ExtractedLabPreview> {
    let lab_date = parse_safe_date(lab_obj.get("date"))
        .or_else(|| parse_safe_date(top_level.get("date")))
        .unwrap_or_else(today_local);
    let lab_name = opt_trimmed_str(lab_obj, "lab_name", None);
    let extracted_rows = normalize_extracted(lab_obj);
    let catalog_map = markers_map(conn).await?;

    let mut markers = Vec::with_capacity(extracted_rows.len());
    for row in extracted_rows {
        let canonical = marker_for_unit(conn, &row.marker, row.unit.as_deref()).await?;
        let catalog = catalog_map
            .get(&canonical)
            .or_else(|| catalog_map.get(&normalize_marker(&canonical)));
        let matched_catalog = catalog.is_some();

        let effective_unit = row
            .unit
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
            .or_else(|| catalog.and_then(|c| c.unit.clone()));

        let (ref_low, ref_high) = if row.ref_low.is_none() && row.ref_high.is_none() {
            match catalog {
                Some(cat) if units_compatible(cat.unit.as_deref(), effective_unit.as_deref()) => {
                    (cat.ref_low, cat.ref_high)
                }
                _ => (None, None),
            }
        } else {
            (row.ref_low, row.ref_high)
        };

        let flag = lab_flag(
            &canonical,
            row.value,
            effective_unit.as_deref(),
            ref_low,
            ref_high,
        );
        let duplicate = lab_result_duplicate_exists(conn, lab_date, &canonical, row.value).await?;

        markers.push(EnrichedLabRow {
            marker: canonical,
            value: row.value,
            unit: effective_unit,
            ref_low,
            ref_high,
            flag,
            matched_catalog,
            duplicate,
        });
    }

    Ok(ExtractedLabPreview {
        date: format_date(lab_date),
        lab_name,
        markers,
    })
}

fn parse_declared_doc_type(extracted: &Value) -> Option<DocType> {
    match extracted
        .get("doc_type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("labs") => Some(DocType::Labs),
        Some("record") => Some(DocType::Record),
        Some("mixed") => Some(DocType::Mixed),
        _ => None,
    }
}

/// Store one unified extraction in `raw_payloads` (`domain = "medical"`,
/// `source = "doc_parser"`), handle `_unparsed`, enrich any extracted lab rows
/// against the marker catalog and existing `lab_results`, and sanitize clinical
/// record metadata.
pub async fn parse_medical_upload(
    conn: &mut Conn,
    extracted: Value,
    external_id: &str,
) -> CoreResult<MedicalUploadPreview> {
    let raw_row = raw_payload_service::upsert_raw_payload(
        conn,
        Domain::Medical.as_str(),
        Source::DocParser.as_str(),
        external_id,
        extracted.clone(),
    )
    .await?;
    let raw_id = raw_row.int("id");

    if extracted.get("_unparsed").is_some() {
        return Ok(MedicalUploadPreview {
            ok: false,
            reason: Some("unreadable".to_string()),
            message: Some(i18n::t("labs.upload_unreadable", &[])),
            raw_payload_id: raw_id,
            external_id: external_id.to_string(),
            doc_type: None,
            lab: None,
            record: None,
        });
    }

    let declared = parse_declared_doc_type(&extracted);

    // Support nested `lab` object as well as a flat `{results: [...]}` shape.
    let lab_val = extracted.get("lab").filter(|v| v.is_object()).or_else(|| {
        extracted
            .get("results")
            .and_then(|v| v.as_array())
            .map(|_| &extracted)
    });
    let rec_val = extracted.get("record").filter(|v| v.is_object());

    let lab = match lab_val {
        Some(lv) => {
            let preview = build_lab_preview(conn, lv, &extracted).await?;
            if !preview.markers.is_empty() || matches!(declared, Some(DocType::Labs)) {
                Some(preview)
            } else {
                None
            }
        }
        None => None,
    };

    let record = match rec_val {
        Some(rv) => {
            let preview = extract_record_preview(rv, &extracted);
            if record_has_content(&preview)
                || matches!(declared, Some(DocType::Record | DocType::Mixed))
            {
                Some(preview)
            } else {
                None
            }
        }
        None => None,
    };

    let doc_type = match (&lab, &record) {
        (Some(_), Some(_)) => Some(DocType::Mixed),
        (Some(_), None) => Some(DocType::Labs),
        (None, Some(_)) => Some(DocType::Record),
        (None, None) => declared,
    };

    let Some(doc_type) = doc_type else {
        return Ok(MedicalUploadPreview {
            ok: false,
            reason: Some("unreadable".to_string()),
            message: Some(i18n::t("labs.upload_unreadable", &[])),
            raw_payload_id: raw_id,
            external_id: external_id.to_string(),
            doc_type: None,
            lab: None,
            record: None,
        });
    };

    Ok(MedicalUploadPreview {
        ok: true,
        reason: None,
        message: None,
        raw_payload_id: raw_id,
        external_id: external_id.to_string(),
        doc_type: Some(doc_type),
        lab,
        record,
    })
}

/// Full unified upload flow: run vision extraction, then persist raw JSON and
/// build the enriched preview.
///
/// Callers must NOT hold an open DB transaction when calling this helper
/// because it performs network I/O against the vision model first. Prefer
/// calling [`extract_document_from_file`] before acquiring a transaction and
/// [`parse_medical_upload`] inside the transaction.
pub async fn parse_medical_upload_with_vision<L: LabLlmClient + ?Sized>(
    conn: &mut Conn,
    file_bytes: &[u8],
    llm: &L,
    content_type: &str,
    filename: Option<&str>,
    external_id: &str,
    hint: ExtractHint,
) -> CoreResult<MedicalUploadPreview> {
    let extracted =
        extract_document_from_file(file_bytes, llm, content_type, filename, hint).await?;
    parse_medical_upload(conn, extracted, external_id).await
}

/// Record that the owner discarded a unified medical upload preview.
pub async fn reject_medical_upload(conn: &mut Conn, raw_payload_id: i64) -> CoreResult<bool> {
    raw_payload_service::reject_upload(conn, raw_payload_id, Domain::Medical.as_str()).await
}
