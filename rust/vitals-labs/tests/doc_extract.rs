//! Tests for unified vision document extraction (`doc_extract`), including
//! labs, record, mixed, `_unparsed`, catalog enrichment, duplicate detection,
//! and reject flows.

mod common;

use std::sync::Mutex;

use jiff::civil::Date;
use serde_json::{json, Value};
use vitals_core::db::DbRowHelpers;
use vitals_core::raw_payload_service;
use vitals_labs::doc_extract::{
    self, DocType, ExtractHint, ExtractedFollowUp, UNIFIED_EXTRACT_SYSTEM,
};
use vitals_labs::labs_service::{self, LabLlmClient, NewLabResult};

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

#[derive(Default)]
struct CapturedCall {
    prompt: String,
    system: String,
    image_urls: Vec<String>,
}

struct FakeLlm {
    payload: Value,
    calls: Mutex<Vec<CapturedCall>>,
}

impl FakeLlm {
    fn new(payload: Value) -> Self {
        Self {
            payload,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<CapturedCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| CapturedCall {
                prompt: c.prompt.clone(),
                system: c.system.clone(),
                image_urls: c.image_urls.clone(),
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl LabLlmClient for FakeLlm {
    async fn extract_json(
        &self,
        prompt: &str,
        system: &str,
        image_urls: Vec<String>,
    ) -> vitals_core::errors::CoreResult<Value> {
        self.calls.lock().unwrap().push(CapturedCall {
            prompt: prompt.to_string(),
            system: system.to_string(),
            image_urls,
        });
        Ok(self.payload.clone())
    }
}

#[tokio::test]
async fn extract_document_passes_hint_specific_prompt_and_system_schema() {
    assert_eq!(ExtractHint::from_str_opt(None), ExtractHint::Auto);
    assert_eq!(ExtractHint::from_str_opt(Some("labs")), ExtractHint::Labs);
    assert_eq!(
        ExtractHint::from_str_opt(Some("RECORD")),
        ExtractHint::Record
    );
    assert_eq!(ExtractHint::from_str_opt(Some("other")), ExtractHint::Auto);

    let llm = FakeLlm::new(json!({"doc_type": "labs", "lab": {"results": []}}));
    for hint in [ExtractHint::Auto, ExtractHint::Labs, ExtractHint::Record] {
        doc_extract::extract_document_with_urls(
            &llm,
            vec!["data:image/png;base64,AAAA".to_string()],
            hint,
        )
        .await
        .unwrap();
    }

    let calls = llm.calls();
    assert_eq!(calls.len(), 3);
    assert_ne!(calls[0].prompt, calls[1].prompt);
    assert_ne!(calls[1].prompt, calls[2].prompt);
    assert_ne!(calls[0].prompt, calls[2].prompt);
    for call in &calls {
        assert_eq!(call.system, UNIFIED_EXTRACT_SYSTEM);
        assert_eq!(call.image_urls, vec!["data:image/png;base64,AAAA"]);
    }
}

#[tokio::test]
async fn parse_medical_upload_labs_enriches_catalog_flags_units_and_duplicates() {
    let mut t = common::setup().await;

    // Seed catalog + existing results:
    // 1. Ferritin in ng/mL (30..400), existing result on 2026-06-10 with value 95.0.
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(d(2026, 6, 10), "Ferritin", 95.0)
            .unit("ng/mL")
            .range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    // 2. Testosterone in nmol/L (8.64..29.0) so a ng/dL upload triggers unit-qualified naming.
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(d(2026, 5, 1), "Testosterone", 20.0)
            .unit("nmol/L")
            .range(Some(8.64), Some(29.0)),
    )
    .await
    .unwrap();

    let extracted = json!({
        "doc_type": "labs",
        "lab": {
            "date": "2026-06-10",
            "lab_name": "  Synevo  ",
            "results": [
                // Matches catalog, missing range -> backfilled from catalog; matches existing value within 1e-6 -> duplicate.
                {"marker": "ferritin", "value": 95.0000001, "unit": "ng/mL", "ref_low": null, "ref_high": null},
                // Alias normalized to ТТГ, not yet in catalog, out of range -> high.
                {"marker": "определение тиреотропина, тиротропина, тиреоидного гормона (ттг)", "value": 5.5, "unit": "мМЕ/л", "ref_low": 0.4, "ref_high": 4.0},
                // Unit differs from catalog nmol/L -> routed to Testosterone (ng/dL), no mismatched range applied.
                {"marker": "Testosterone", "value": 550.0, "unit": "ng/dL", "ref_low": null, "ref_high": null},
                // Physiologically implausible hemoglobin in g/L -> suspect flag.
                {"marker": "Гемоглобин", "value": 900.0, "unit": "г/л", "ref_low": 130.0, "ref_high": 170.0}
            ]
        },
        "record": null
    });

    let preview =
        doc_extract::parse_medical_upload(&mut t.conn, extracted, "medical/lab-panel.pdf")
            .await
            .unwrap();

    assert!(preview.ok);
    assert_eq!(preview.doc_type, Some(DocType::Labs));
    assert!(preview.record.is_none());
    assert!(preview.raw_payload_id.is_some());

    let lab = preview.lab.unwrap();
    assert_eq!(lab.date, "2026-06-10");
    assert_eq!(lab.lab_name.as_deref(), Some("Synevo"));
    assert_eq!(lab.markers.len(), 4);

    let ferritin = &lab.markers[0];
    assert_eq!(ferritin.marker, "Ferritin");
    assert_eq!(ferritin.ref_low, Some(30.0));
    assert_eq!(ferritin.ref_high, Some(400.0));
    assert_eq!(ferritin.flag.as_deref(), Some("normal"));
    assert!(ferritin.matched_catalog);
    assert!(ferritin.duplicate);

    let tsh = &lab.markers[1];
    assert_eq!(tsh.marker, "ТТГ");
    assert_eq!(tsh.flag.as_deref(), Some("high"));
    assert!(!tsh.matched_catalog);
    assert!(!tsh.duplicate);

    let testo = &lab.markers[2];
    assert_eq!(testo.marker, "Testosterone (ng/dL)");
    assert_eq!(testo.ref_low, None);
    assert_eq!(testo.ref_high, None);
    assert_eq!(testo.flag, None);
    assert!(!testo.matched_catalog);
    assert!(!testo.duplicate);

    let hb = &lab.markers[3];
    assert_eq!(hb.marker, "Гемоглобин");
    assert_eq!(hb.flag.as_deref(), Some("suspect"));

    // Stored raw payload has domain="medical", source="doc_parser", unprocessed.
    let raw = raw_payload_service::find_raw_payload(
        &mut t.conn,
        "medical",
        "doc_parser",
        "medical/lab-panel.pdf",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(raw.int("id"), preview.raw_payload_id);
    assert!(raw.opt_datetime("processed_at").is_none());

    // EnrichedLabRow implements MarkerLike so callers can pass non-duplicates to confirm_upload.
    let to_confirm: Vec<_> = lab
        .markers
        .into_iter()
        .filter(|m| !m.duplicate && m.flag.as_deref() != Some("suspect"))
        .collect();
    let confirmed = labs_service::confirm_upload(
        &mut t.conn,
        d(2026, 6, 10),
        &to_confirm,
        lab.lab_name.as_deref(),
        preview.raw_payload_id,
        false,
    )
    .await
    .unwrap();
    assert_eq!(confirmed.created, 2);
}

#[tokio::test]
async fn parse_medical_upload_record_sanitizes_kind_dates_and_follow_ups() {
    let mut t = common::setup().await;

    let extracted = json!({
        "doc_type": "record",
        "lab": null,
        "record": {
            "date": "2026-06-12",
            "kind": "not_a_real_kind",
            "title": "  Neurology MRI Summary  ",
            "specialty": "Neurology",
            "doctor": "Dr. Patel",
            "clinic": "Metro Imaging",
            "summary": "No acute intracranial abnormality",
            "findings": "Normal ventricles and parenchyma",
            "recommendations": "Follow up in 6 months",
            "body": "Full radiology narrative...",
            "follow_up_date": "2026-02-30",
            "follow_ups": [
                {"title": "Repeat TSH panel", "date": "2026-09-12", "domain": "labs"},
                {"title": "Control visit", "date": "not-a-date", "domain": "invalid_domain"},
                {"title": "   ", "date": "2026-09-12", "domain": "medical"}
            ]
        }
    });

    let preview = doc_extract::parse_medical_upload(&mut t.conn, extracted, "medical/mri-1.pdf")
        .await
        .unwrap();

    assert!(preview.ok);
    assert_eq!(preview.doc_type, Some(DocType::Record));
    assert!(preview.lab.is_none());
    let rec = preview.record.unwrap();
    assert_eq!(rec.date, "2026-06-12");
    assert_eq!(rec.kind, "other");
    assert_eq!(rec.title, "Neurology MRI Summary");
    assert_eq!(rec.specialty.as_deref(), Some("Neurology"));
    assert_eq!(rec.doctor.as_deref(), Some("Dr. Patel"));
    assert_eq!(rec.clinic.as_deref(), Some("Metro Imaging"));
    assert_eq!(
        rec.summary.as_deref(),
        Some("No acute intracranial abnormality")
    );
    assert_eq!(rec.follow_up_date, None);
    assert_eq!(
        rec.follow_ups,
        vec![
            ExtractedFollowUp {
                title: "Repeat TSH panel".to_string(),
                date: Some("2026-09-12".to_string()),
                domain: Some("labs".to_string()),
            },
            ExtractedFollowUp {
                title: "Control visit".to_string(),
                date: None,
                domain: None,
            },
        ]
    );

    // Valid uppercase kind and valid follow_up_date are normalized and preserved.
    let valid_kind = doc_extract::parse_medical_upload(
        &mut t.conn,
        json!({
            "doc_type": "record",
            "record": {
                "date": "2026-06-13",
                "kind": "IMAGING",
                "title": "Chest X-Ray",
                "follow_up_date": "2026-08-01"
            }
        }),
        "medical/xray.jpg",
    )
    .await
    .unwrap();
    let xray = valid_kind.record.unwrap();
    assert_eq!(xray.kind, "imaging");
    assert_eq!(xray.follow_up_date.as_deref(), Some("2026-08-01"));
}

#[tokio::test]
async fn parse_medical_upload_handles_mixed_document_with_vision_helper() {
    let mut t = common::setup().await;
    let payload = json!({
        "doc_type": "mixed",
        "lab": {
            "date": "2026-06-20",
            "lab_name": "Hospital Lab",
            "results": [
                {"marker": "CRP", "value": 12.4, "unit": "mg/L", "ref_low": 0.0, "ref_high": 5.0}
            ]
        },
        "record": {
            "date": "2026-06-20",
            "kind": "discharge",
            "title": "Outpatient discharge summary",
            "specialty": "Internal Medicine",
            "summary": "Acute bronchitis resolving",
            "recommendations": "Recheck CRP in 2 weeks",
            "follow_up_date": "2026-07-04",
            "follow_ups": [
                {"title": "Recheck CRP", "date": "2026-07-04", "domain": "labs"},
                {"title": "Follow-up consult", "date": "2026-07-05", "domain": "medical"}
            ]
        }
    });

    let llm = FakeLlm::new(payload);
    let preview = doc_extract::parse_medical_upload_with_vision(
        &mut t.conn,
        b"\x89PNG\r\n\x1a\n-fake",
        &llm,
        "image/png",
        Some("discharge.png"),
        "medical/mixed-1.png",
        ExtractHint::Auto,
    )
    .await
    .unwrap();

    assert!(preview.ok);
    assert_eq!(preview.doc_type, Some(DocType::Mixed));
    let lab = preview.lab.unwrap();
    assert_eq!(lab.markers.len(), 1);
    assert_eq!(lab.markers[0].marker, "CRP");
    assert_eq!(lab.markers[0].flag.as_deref(), Some("critical_high"));
    assert!(!lab.markers[0].duplicate);

    let rec = preview.record.unwrap();
    assert_eq!(rec.kind, "discharge");
    assert_eq!(rec.follow_ups.len(), 2);
}

#[tokio::test]
async fn parse_medical_upload_handles_unparsed_and_reject_is_domain_scoped() {
    let mut t = common::setup().await;

    let unreadable = doc_extract::parse_medical_upload(
        &mut t.conn,
        json!({"_unparsed": "Sorry, image is too blurry to parse."}),
        "medical/blurry.jpg",
    )
    .await
    .unwrap();
    assert!(!unreadable.ok);
    assert_eq!(unreadable.reason.as_deref(), Some("unreadable"));
    assert!(unreadable.message.is_some());
    assert!(unreadable.doc_type.is_none());
    assert!(unreadable.lab.is_none());
    assert!(unreadable.record.is_none());
    let raw_id = unreadable.raw_payload_id.expect("raw payload stored");

    // Reject stamps _rejected_at and processed_at; second reject returns false.
    assert!(doc_extract::reject_medical_upload(&mut t.conn, raw_id)
        .await
        .unwrap());
    let raw = raw_payload_service::find_raw_payload(
        &mut t.conn,
        "medical",
        "doc_parser",
        "medical/blurry.jpg",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(raw.opt_datetime("processed_at").is_some());
    assert!(raw.json("payload").unwrap().get("_rejected_at").is_some());
    assert!(!doc_extract::reject_medical_upload(&mut t.conn, raw_id)
        .await
        .unwrap());

    // Rejecting a labs-domain raw payload via reject_medical_upload is refused.
    let labs_raw = raw_payload_service::upsert_raw_payload(
        &mut t.conn,
        "labs",
        "lab_parser",
        "labs/only.jpg",
        json!({"results": []}),
    )
    .await
    .unwrap();
    let labs_raw_id = labs_raw.int("id").unwrap();
    assert!(
        !doc_extract::reject_medical_upload(&mut t.conn, labs_raw_id)
            .await
            .unwrap()
    );
}
