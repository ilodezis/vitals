//! Labs service tests ported from test_labs_service.py.

mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::alerts_service as core_alerts;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::CoreError;
use vitals_core::i18n;
use vitals_labs::labs_service::{self, LabLlmClient, NewLabResult};
use vitals_labs::labs_types::MarkerPatch;

fn day() -> Date {
    jiff::civil::date(2026, 6, 10)
}

fn add(date: Date, marker: &str, value: f64) -> NewLabResult {
    NewLabResult::new(date, marker, value)
}

#[test]
fn compute_flag_classifies() {
    assert_eq!(
        labs_service::compute_flag(100.0, Some(30.0), Some(400.0)).as_deref(),
        Some("normal")
    );
    assert_eq!(
        labs_service::compute_flag(25.0, Some(30.0), Some(400.0)).as_deref(),
        Some("low")
    );
    assert_eq!(
        labs_service::compute_flag(450.0, Some(30.0), Some(400.0)).as_deref(),
        Some("high")
    );
    assert_eq!(
        labs_service::compute_flag(700.0, Some(30.0), Some(400.0)).as_deref(),
        Some("critical_high")
    );
    assert_eq!(
        labs_service::compute_flag(50.0, Some(80.0), Some(120.0)).as_deref(),
        Some("critical_low")
    );
    assert_eq!(
        labs_service::compute_flag(70.0, Some(80.0), Some(120.0)).as_deref(),
        Some("low")
    );
    assert_eq!(
        labs_service::compute_flag(2.0, None, Some(3.0)).as_deref(),
        Some("normal")
    );
    assert_eq!(
        labs_service::compute_flag(3.5, None, Some(3.0)).as_deref(),
        Some("high")
    );
    assert_eq!(
        labs_service::compute_flag(4.5, None, Some(3.0)).as_deref(),
        Some("critical_high")
    );
    assert_eq!(labs_service::compute_flag(5.0, None, None), None);
}

#[test]
fn normalize_marker_examples() {
    assert_eq!(
        labs_service::normalize_marker("определение иммунореактивного инсулина"),
        "Инсулин"
    );
    assert_eq!(
        labs_service::normalize_marker("тиреотропный гормон (ттг)"),
        "ТТГ"
    );
    assert_eq!(
        labs_service::normalize_marker("определение холестерина общего"),
        "Холестерин общий"
    );
    assert_eq!(labs_service::normalize_marker("ferritin"), "Ferritin");
    assert_eq!(labs_service::normalize_marker("кальций"), "Кальций");
}

#[tokio::test]
async fn add_result_creates_marker_and_flag() {
    let mut t = common::setup().await;
    let r = labs_service::add_result(
        &mut t.conn,
        add(day(), "TSH", 5.5)
            .unit("mIU/L")
            .range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    assert_eq!(r.flag.as_deref(), Some("high"));
    let markers = labs_service::list_markers(&mut t.conn).await.unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].name, "TSH");
    assert_eq!(markers[0].ref_high, Some(4.0));
}

#[tokio::test]
async fn add_result_falls_back_to_catalog_range() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "Ferritin", 95.0)
            .unit("ng/mL")
            .range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    let r = labs_service::add_result(&mut t.conn, add(day() + 30.days(), "Ferritin", 20.0))
        .await
        .unwrap();
    assert_eq!((r.ref_low, r.ref_high), (Some(30.0), Some(400.0)));
    assert_eq!(r.flag.as_deref(), Some("low"));
}

#[tokio::test]
async fn marker_history_and_latest() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "TSH", 2.0).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(day() + 90.days(), "TSH", 3.0).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    let hist = labs_service::marker_history(&mut t.conn, "TSH")
        .await
        .unwrap();
    assert_eq!(
        hist.iter().map(|p| p.value).collect::<Vec<_>>(),
        vec![2.0, 3.0]
    );
    let latest = labs_service::latest_per_marker(&mut t.conn).await.unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].value, 3.0);
}

#[tokio::test]
async fn refresh_alerts_raises_and_resolves() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "TSH", 5.5).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(active.iter().any(|a| {
        a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
            && a.opt_str("entity_ref")
                .unwrap_or_default()
                .starts_with("TSH:")
    }));
    let later = day() + 90.days();
    labs_service::add_result(
        &mut t.conn,
        add(later, "TSH", 2.0).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)));
}

#[tokio::test]
async fn out_of_range_alert_message_uses_localized_flag() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "Ferritin", 700.0).range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let alert = active
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY))
        .unwrap();
    let msg = alert.str("message").unwrap_or_default();
    assert!(!msg.contains("critical_high"));
    let flag_label = i18n::t("enum.flag.critical_high", &[]);
    assert!(msg.contains(&flag_label));
}

#[tokio::test]
async fn overdue_retest_alert_and_defer() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "Ferritin", 100.0).range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    let marker = labs_service::get_marker(&mut t.conn, "Ferritin")
        .await
        .unwrap()
        .unwrap();
    labs_service::update_marker(
        &mut t.conn,
        marker.id,
        MarkerPatch {
            retest_interval_days: Some(90),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let later = day() + 120.days();
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY)));
    labs_service::defer_retest(&mut t.conn, "Ferritin", later + 30.days(), None)
        .await
        .unwrap();
    let active_immediately = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active_immediately
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY)));
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY)));
}

#[tokio::test]
async fn refresh_alerts_comma_in_ru() {
    let mut t = common::setup().await;
    i18n::set_current_lang("ru");
    let res = async {
        labs_service::add_result(
            &mut t.conn,
            add(day(), "TSH", 51.5).range(Some(0.4), Some(4.0)),
        )
        .await
        .unwrap();
        labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
            .await
            .unwrap();
        let active = core_alerts::list_active(&mut t.conn, Some("labs"))
            .await
            .unwrap();
        let alert = active
            .iter()
            .find(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY))
            .unwrap();
        alert.str("message").unwrap_or_default()
    }
    .await;
    i18n::set_current_lang("en");
    assert!(res.contains("51,5"), "message was {res}");
}

#[tokio::test]
async fn dismissed_out_of_range_alert_stays_hidden_until_new_result() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "TSH", 9.0).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let alert = active
        .iter()
        .find(|a| {
            a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
                && a.opt_str("entity_ref")
                    .unwrap_or_default()
                    .starts_with("TSH:")
        })
        .cloned()
        .expect("alert raised");
    let alert_id = alert.int("id").unwrap();
    let old_entity = alert.opt_str("entity_ref").unwrap();
    core_alerts::resolve_alert(&mut t.conn, alert_id)
        .await
        .unwrap();

    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active.iter().any(|a| {
        a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
            && a.opt_str("entity_ref")
                .unwrap_or_default()
                .starts_with("TSH:")
    }));

    let next_day = day() + 1.day();
    labs_service::refresh_alerts(&mut t.conn, Some(next_day), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active.iter().any(|a| {
        a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
            && a.opt_str("entity_ref")
                .unwrap_or_default()
                .starts_with("TSH:")
    }));

    labs_service::add_result(
        &mut t.conn,
        add(next_day, "TSH", 9.5).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(next_day), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let new_alerts: Vec<_> = active
        .iter()
        .filter(|a| {
            a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
                && a.opt_str("entity_ref")
                    .unwrap_or_default()
                    .starts_with("TSH:")
        })
        .collect();
    assert_eq!(new_alerts.len(), 1);
    assert_ne!(new_alerts[0].opt_str("entity_ref").unwrap(), old_entity);
}

#[tokio::test]
async fn new_out_of_range_result_supersedes_previous_alert() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "TSH", 9.0).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let old_entity = active
        .iter()
        .find(|a| {
            a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
                && a.opt_str("entity_ref")
                    .unwrap_or_default()
                    .starts_with("TSH:")
        })
        .unwrap()
        .opt_str("entity_ref")
        .unwrap();

    let next_day = day() + 1.day();
    labs_service::add_result(
        &mut t.conn,
        add(next_day, "TSH", 9.8).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(next_day), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let tsh_alerts: Vec<_> = active
        .iter()
        .filter(|a| {
            a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)
                && a.opt_str("entity_ref")
                    .unwrap_or_default()
                    .starts_with("TSH:")
        })
        .collect();
    assert_eq!(tsh_alerts.len(), 1);
    assert_ne!(tsh_alerts[0].opt_str("entity_ref").unwrap(), old_entity);
}

#[tokio::test]
async fn dismissed_retest_due_alert_stays_hidden_until_new_result() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "Ferritin", 100.0).range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    let marker = labs_service::get_marker(&mut t.conn, "Ferritin")
        .await
        .unwrap()
        .unwrap();
    labs_service::update_marker(
        &mut t.conn,
        marker.id,
        MarkerPatch {
            retest_interval_days: Some(90),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let later = day() + 120.days();
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let alert = active
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY))
        .cloned()
        .unwrap();
    core_alerts::resolve_alert(&mut t.conn, alert.int("id").unwrap())
        .await
        .unwrap();
    let much_later = day() + 200.days();
    labs_service::refresh_alerts(&mut t.conn, Some(much_later), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY)));

    let retest_date = day() + 210.days();
    labs_service::add_result(
        &mut t.conn,
        add(retest_date, "Ferritin", 90.0).range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    let final_check = retest_date + 100.days();
    labs_service::refresh_alerts(&mut t.conn, Some(final_check), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY)));
}

struct FakeLlm {
    payload: Value,
    image_urls: std::sync::Mutex<Vec<String>>,
}

impl FakeLlm {
    fn new(payload: Value) -> Self {
        Self {
            payload,
            image_urls: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn urls(&self) -> Vec<String> {
        self.image_urls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LabLlmClient for FakeLlm {
    async fn extract_json(
        &self,
        _prompt: &str,
        _system: &str,
        image_urls: Vec<String>,
    ) -> vitals_core::errors::CoreResult<Value> {
        self.image_urls.lock().unwrap().extend(image_urls);
        Ok(self.payload.clone())
    }
}

fn extract_payload() -> Value {
    json!({
        "date": "2026-06-10",
        "lab_name": "Synevo",
        "results": [
            {"marker": "Ferritin", "value": 95, "unit": "ng/mL", "ref_low": 30, "ref_high": 400},
            {"marker": "TSH", "value": 5.5, "unit": "mIU/L", "ref_low": 0.4, "ref_high": 4.0}
        ]
    })
}

#[tokio::test]
async fn extract_and_ingest() {
    let mut t = common::setup().await;
    let payload = extract_payload();
    let llm = FakeLlm::new(payload.clone());
    let extracted = labs_service::extract_from_file(
        b"\x89PNG\r\n\x1a\n-fake-image-bytes",
        &llm,
        "image/png",
        None,
    )
    .await
    .unwrap();
    assert_eq!(extracted, payload);
    assert!(llm.urls()[0].starts_with("data:image/png;base64,"));

    let summary = labs_service::ingest_extracted(&mut t.conn, &extracted, Some("doc1"), false)
        .await
        .unwrap();
    assert_eq!((summary.created, summary.skipped), (2, 0));
    let markers: std::collections::HashSet<_> =
        summary.results.iter().map(|r| r.marker.clone()).collect();
    assert!(markers.contains("Ferritin") && markers.contains("TSH"));

    let tsh = labs_service::list_results(&mut t.conn, Some("TSH"), None, 200)
        .await
        .unwrap();
    assert_eq!(tsh[0].flag.as_deref(), Some("high"));
    assert_eq!(tsh[0].source, "lab_parser");

    let raw = vitals_core::raw_payload_service::find_raw_payload(
        &mut t.conn,
        "labs",
        "lab_parser",
        "doc1",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(raw.opt_datetime("processed_at").is_some());

    let summary2 = labs_service::ingest_extracted(&mut t.conn, &extracted, Some("doc1"), false)
        .await
        .unwrap();
    assert_eq!((summary2.created, summary2.skipped), (0, 2));
    assert!(summary2.results.is_empty());
    let all = labs_service::list_results(&mut t.conn, None, None, 200)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
}

#[tokio::test]
async fn extract_with_urls_handles_multipage_pdf_pages() {
    let page_urls = vitals_integrations::vision::pdf_pages_to_image_urls(
        &[b"page-1".to_vec(), b"page-2".to_vec()],
        10,
    );
    assert_eq!(page_urls.len(), 2);
    let payload = extract_payload();
    let llm = FakeLlm::new(payload.clone());
    let extracted = labs_service::extract_with_urls(&llm, page_urls)
        .await
        .unwrap();
    assert_eq!(extracted, payload);
    let urls = llm.urls();
    assert_eq!(urls.len(), 2);
    assert!(urls.iter().all(|u| u.starts_with("data:image/png;base64,")));

    // PDF bytes without a renderer report the integrations vision limitation.
    let err = labs_service::extract_from_file(b"%PDF-1.4", &llm, "application/pdf", None).await;
    assert!(err.is_err());
}

#[tokio::test]
async fn add_result_normalizes_marker_name() {
    let mut t = common::setup().await;
    let r1 = labs_service::add_result(
        &mut t.conn,
        add(day(), "определение иммунореактивного инсулина", 38.0),
    )
    .await
    .unwrap();
    let r2 = labs_service::add_result(&mut t.conn, add(day() + 1.day(), "Инсулин", 9.0))
        .await
        .unwrap();
    assert_eq!(r1.marker, "Инсулин");
    assert_eq!(r2.marker, "Инсулин");
    let markers = labs_service::list_markers(&mut t.conn).await.unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].name, "Инсулин");
    let hist = labs_service::marker_history(&mut t.conn, "Инсулин")
        .await
        .unwrap();
    assert_eq!(
        hist.iter().map(|p| p.value).collect::<Vec<_>>(),
        vec![38.0, 9.0]
    );
}

#[tokio::test]
async fn add_result_rejects_nameless_marker() {
    let mut t = common::setup().await;
    let err = labs_service::add_result(&mut t.conn, add(day(), "   ", 5.0)).await;
    assert!(matches!(err, Err(CoreError::Validation(_))));
}

#[tokio::test]
async fn add_result_rejects_implausible_value() {
    let mut t = common::setup().await;
    for bad in [f64::NAN, f64::INFINITY, 1e12] {
        let err = labs_service::add_result(&mut t.conn, add(day(), "Ferritin", bad)).await;
        assert!(matches!(err, Err(CoreError::Validation(_))), "value {bad}");
    }
}

#[tokio::test]
async fn add_result_allows_negative_and_large_real_values() {
    let mut t = common::setup().await;
    labs_service::add_result(&mut t.conn, add(day(), "Base excess", -3.5))
        .await
        .unwrap();
    labs_service::add_result(&mut t.conn, add(day(), "Platelets", 250000.0))
        .await
        .unwrap();
    let rows = labs_service::list_results(&mut t.conn, Some("Base excess"), None, 200)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn ingest_skips_bad_row_and_keeps_the_rest() {
    let mut t = common::setup().await;
    let extracted = json!({
        "date": "2026-06-11",
        "results": [
            {"marker": "Ferritin", "value": 95},
            {"marker": "Junk", "value": 1e12}
        ]
    });
    let summary = labs_service::ingest_extracted(&mut t.conn, &extracted, Some("doc-bad"), false)
        .await
        .unwrap();
    assert_eq!((summary.created, summary.skipped), (1, 1));
}

#[test]
fn unparsed_llm_reply_is_kept_verbatim() {
    let out = json!({"_unparsed": "Sorry, I cannot read this image."});
    assert!(labs_service::normalize_extracted(&out).is_empty());
    let truncated = json!({"_unparsed": "{\"results\": []}", "_truncated": true});
    assert!(labs_service::normalize_extracted(&truncated).is_empty());
}

#[tokio::test]
async fn upload_preview_reject_and_confirm_flow() {
    let mut t = common::setup().await;
    let payload = extract_payload();
    let preview = labs_service::parse_upload(&mut t.conn, payload.clone(), "labs/doc1.png")
        .await
        .unwrap();
    assert!(preview.ok);
    let lab = preview.lab.unwrap();
    assert_eq!(lab.date, "2026-06-10");
    assert_eq!(lab.lab_name.as_deref(), Some("Synevo"));
    assert_eq!(lab.file_key.as_deref(), Some("labs/doc1.png"));
    assert_eq!(lab.markers.len(), 2);
    let raw_id = lab.raw_payload_id.unwrap();

    // Reject closes the raw row and stamps _rejected_at; second reject is a no-op.
    assert!(labs_service::reject_upload(&mut t.conn, raw_id)
        .await
        .unwrap());
    let raw = vitals_core::raw_payload_service::find_raw_payload(
        &mut t.conn,
        "labs",
        "lab_parser",
        "labs/doc1.png",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(raw.opt_datetime("processed_at").is_some());
    assert!(raw.json("payload").unwrap().get("_rejected_at").is_some());
    assert!(!labs_service::reject_upload(&mut t.conn, raw_id)
        .await
        .unwrap());

    // Unreadable reply still stored raw; preview says unreadable.
    let unreadable =
        labs_service::parse_upload(&mut t.conn, json!({"_unparsed": "Sorry"}), "labs/bad.png")
            .await
            .unwrap();
    assert!(!unreadable.ok);
    assert_eq!(unreadable.reason.as_deref(), Some("unreadable"));
    assert!(unreadable.lab.is_none());

    // Confirm a fresh upload.
    let preview2 = labs_service::parse_upload(&mut t.conn, payload, "labs/doc2.png")
        .await
        .unwrap();
    let lab2 = preview2.lab.unwrap();
    let res = labs_service::confirm_upload(
        &mut t.conn,
        jiff::civil::date(2026, 6, 10),
        &lab2.markers,
        lab2.lab_name.as_deref(),
        lab2.raw_payload_id,
        false,
    )
    .await
    .unwrap();
    assert!(res.ok);
    assert_eq!(res.created, 2);
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)));
    let raw2 = vitals_core::raw_payload_service::find_raw_payload(
        &mut t.conn,
        "labs",
        "lab_parser",
        "labs/doc2.png",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(raw2.opt_datetime("processed_at").is_some());
}

#[tokio::test]
async fn update_and_delete_result_refresh_flag_and_alerts() {
    let mut t = common::setup().await;
    let row = labs_service::add_result(
        &mut t.conn,
        add(day(), "Ferritin", 700.0).range(Some(30.0), Some(400.0)),
    )
    .await
    .unwrap();
    assert_eq!(row.flag.as_deref(), Some("critical_high"));
    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let updated = labs_service::update_result(
        &mut t.conn,
        row.id,
        vitals_labs::labs_types::UpdateLabResult {
            value: Some(100.0),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(updated.flag.as_deref(), Some("normal"));
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY)));
    assert!(labs_service::delete_result(&mut t.conn, row.id)
        .await
        .unwrap());
    assert!(!labs_service::delete_result(&mut t.conn, row.id)
        .await
        .unwrap());
    assert!(labs_service::get_result(&mut t.conn, row.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn collect_builds_dashboard_payload() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(day(), "TSH", 5.5).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(day(), "25-ОН витамин D", 45.0).range(Some(30.0), Some(100.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(day(), "ТТГ", 2.0).range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    let data = labs_service::collect(&mut t.conn).await.unwrap();
    assert_eq!(data["collectedIso"], "2026-06-10");
    assert_eq!(data["lab"], "Инвитро");
    assert_eq!(data["source"], "manual");
    let markers = data["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 3);
    let tsh = markers.iter().find(|m| m["name"] == "TSH").unwrap();
    assert_eq!(tsh["groupKey"], "thyroid");
    assert_eq!(tsh["group"], "Щитовидная");
    assert_eq!(tsh["decimals"], 1);
    assert_eq!(tsh["history"].as_array().unwrap().len(), 1);
    assert_eq!(tsh["history"][0]["dateIso"], "2026-06-10");
    let d = markers
        .iter()
        .find(|m| m["name"] == "25-ОН витамин D")
        .unwrap();
    assert_eq!(d["groupKey"], "minerals_vitamins");
    let ttg = markers.iter().find(|m| m["name"] == "ТТГ").unwrap();
    assert_eq!(ttg["groupKey"], "thyroid");
    assert_eq!(ttg["group"], "Щитовидная");
    let full = labs_service::collect_with_catalog(&mut t.conn)
        .await
        .unwrap();
    assert_eq!(full["catalog"].as_array().unwrap().len(), 3);
    assert_eq!(full["catalog"][0]["retestIntervalDays"], Value::Null);
}

#[tokio::test]
async fn dismissed_out_of_range_does_not_suppress_retest_due() {
    let mut t = common::setup().await;
    labs_service::create_marker(
        &mut t.conn,
        vitals_labs::labs_types::MarkerInput {
            name: "Potassium".to_string(),
            retest_interval_days: Some(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let row = labs_service::add_result(
        &mut t.conn,
        add(day(), "Potassium", 6.0).range(Some(3.5), Some(5.0)),
    )
    .await
    .unwrap();
    let later = day() + 45.days();
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let active = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let oor = active
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY))
        .unwrap();
    core_alerts::resolve_alert(&mut t.conn, oor.int("id").unwrap())
        .await
        .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let after = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    assert!(after.iter().any(|a| {
        a.str("alert_key").as_deref() == Some(labs_service::RETEST_DUE_KEY)
            && a.str("entity_ref").as_deref() == Some(&format!("Potassium:{}", row.id))
    }));
}

#[tokio::test]
async fn ingest_extracted_dedupes_aliases() {
    let mut t = common::setup().await;
    let first = json!({
        "date": "2026-06-10",
        "results": [{"marker": "Холестерин общий", "value": 5.2, "unit": "mmol/l"}]
    });
    let s1 = labs_service::ingest_extracted(&mut t.conn, &first, Some("doc-a"), false)
        .await
        .unwrap();
    assert_eq!(s1.created, 1);
    let second = json!({
        "date": "2026-06-10",
        "results": [{"marker": "холестерин", "value": 5.2, "unit": "mmol/l"}]
    });
    let s2 = labs_service::ingest_extracted(&mut t.conn, &second, Some("doc-b"), false)
        .await
        .unwrap();
    assert_eq!(s2.created, 0);
    assert_eq!(s2.skipped, 1);
}

#[tokio::test]
async fn update_result_enforces_conflict_rules() {
    let mut t = common::setup().await;
    struct PotassiumSuppResolver;
    #[async_trait::async_trait]
    impl vitals_core::conflict_engine::DomainResolver for PotassiumSuppResolver {
        async fn resolve(
            &self,
            _conn: &mut vitals_core::db::Conn,
        ) -> vitals_core::errors::CoreResult<Vec<Value>> {
            Ok(vec![json!({"key": "potassium", "active": true})])
        }
    }
    vitals_core::conflict_engine::register_domain_resolver(
        "supplements",
        std::sync::Arc::new(PotassiumSuppResolver),
    );
    t.conn
        .execute(
            "INSERT INTO conflict_rules (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, created_at, updated_at) \
             VALUES ('test.high_k', 'hard_block', 'supplements', ?, 'labs', ?, 'block', 'Blocked high potassium', true, datetime('now'), datetime('now'))",
            vec![
                vitals_core::db::SqlVal::Json(json!({"key": "potassium", "active": true})),
                vitals_core::db::SqlVal::Json(json!({"marker": "Potassium", "value": {"$gt": 5.5}})),
            ],
        )
        .await
        .unwrap();
    let today = vitals_core::timeutils::today_local();
    let saved = labs_service::add_result(
        &mut t.conn,
        add(today, "Potassium", 4.5).range(Some(3.5), Some(5.0)),
    )
    .await
    .unwrap();
    let blocked = labs_service::update_result(
        &mut t.conn,
        saved.id,
        vitals_labs::labs_types::UpdateLabResult {
            value: Some(6.0),
            ..Default::default()
        },
    )
    .await;
    assert!(
        matches!(
            blocked,
            Err(vitals_core::errors::CoreError::ConflictBlocked { .. })
        ),
        "expected ConflictBlocked, got {blocked:?}"
    );
    let overridden = labs_service::update_result_with_override(
        &mut t.conn,
        saved.id,
        vitals_labs::labs_types::UpdateLabResult {
            value: Some(6.0),
            ..Default::default()
        },
        true,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(overridden.value, 6.0);
}

#[test]
fn embedded_snp_catalog_is_valid() {
    assert!(vitals_labs::genetics_vcf::try_load_snp_catalog().is_ok());
    assert!(
        vitals_labs::genetics_vcf::parse_vcf_line("1\t100\trsfoo\tA\tG\t.\t.\t.\tGT\t0/1")
            .is_none()
    );
}

#[test]
fn inverted_ref_range_does_not_force_critical_low() {
    assert_eq!(
        labs_service::compute_flag(9.0, Some(10.0), Some(5.0)).as_deref(),
        Some("low")
    );
}

#[tokio::test]
async fn collect_uses_max_date_metadata_and_marks_older_out_of_range_as_retest() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 3, 1), "MarkerOld", 120.0)
            .unit("u1")
            .range(Some(10.0), Some(100.0))
            .lab_name("OlderLab")
            .source("manual"),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "MarkerFresh", 50.0)
            .unit("u1")
            .range(Some(10.0), Some(100.0))
            .lab_name("LatestLab")
            .source("lab_parser"),
    )
    .await
    .unwrap();

    let view = labs_service::collect(&mut t.conn).await.unwrap();
    assert_eq!(view["collectedIso"], "2026-06-10");
    assert_eq!(view["lab"], "LatestLab");
    assert_eq!(view["source"], "lab_parser");
    assert_eq!(view["outOfRangeCount"], 0);

    let markers = view["markers"].as_array().unwrap();
    let old = markers.iter().find(|m| m["name"] == "MarkerOld").unwrap();
    let fresh = markers.iter().find(|m| m["name"] == "MarkerFresh").unwrap();
    assert_eq!(old["dateIso"], "2026-03-01");
    assert_eq!(old["freshness"], "retest");
    assert_eq!(old["flag"], "high");
    assert_eq!(fresh["dateIso"], "2026-06-10");
    assert_eq!(fresh["freshness"], "latest");
    assert_eq!(fresh["flag"], "normal");
}

#[tokio::test]
async fn collect_applies_seven_day_latest_window_inclusively() {
    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "DayZero", 50.0)
            .unit("u1")
            .range(Some(10.0), Some(100.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 3), "DaySeven", 110.0)
            .unit("u1")
            .range(Some(10.0), Some(100.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 2), "DayEightHigh", 110.0)
            .unit("u1")
            .range(Some(10.0), Some(100.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 2), "DayEightNormal", 50.0)
            .unit("u1")
            .range(Some(10.0), Some(100.0)),
    )
    .await
    .unwrap();

    let view = labs_service::collect(&mut t.conn).await.unwrap();
    assert_eq!(view["outOfRangeCount"], 1);
    let markers = view["markers"].as_array().unwrap();
    let find = |name: &str| markers.iter().find(|m| m["name"] == name).unwrap();
    assert_eq!(find("DayZero")["freshness"], "latest");
    assert_eq!(find("DaySeven")["freshness"], "latest");
    assert_eq!(find("DayEightHigh")["freshness"], "retest");
    assert_eq!(find("DayEightNormal")["freshness"], "archive");
}

#[tokio::test]
async fn collect_marks_old_out_of_range_with_fresh_unit_analog_as_archive() {
    let mut t = common::setup().await;
    // Different unit variant gets separate marker name and history.
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 1, 10), "MarkerA", 15.0)
            .unit("u1")
            .range(Some(2.0), Some(10.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "MarkerA", 5.0)
            .unit("u2")
            .range(Some(1.0), Some(10.0)),
    )
    .await
    .unwrap();
    // Non-unit parenthetical must not be treated as an analog of the base name.
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 1, 10), "MarkerB", 15.0)
            .unit("u1")
            .range(Some(2.0), Some(10.0)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "MarkerB (25-OH)", 5.0)
            .unit("u1")
            .range(Some(1.0), Some(10.0)),
    )
    .await
    .unwrap();

    assert_eq!(
        labs_service::base_marker_key("MarkerX (пмоль/л)"),
        labs_service::base_marker_key("MarkerX")
    );
    assert_ne!(
        labs_service::base_marker_key("MarkerB (25-OH)"),
        labs_service::base_marker_key("MarkerB")
    );

    let view = labs_service::collect(&mut t.conn).await.unwrap();
    let markers = view["markers"].as_array().unwrap();
    let a_old = markers.iter().find(|m| m["name"] == "MarkerA").unwrap();
    let a_new = markers
        .iter()
        .find(|m| m["name"] == "MarkerA (u2)")
        .unwrap();
    let b_old = markers.iter().find(|m| m["name"] == "MarkerB").unwrap();
    assert_eq!(a_old["freshness"], "archive");
    assert_eq!(a_new["freshness"], "latest");
    assert_eq!(a_old["history"].as_array().unwrap().len(), 1);
    assert_eq!(a_new["history"].as_array().unwrap().len(), 1);
    assert_eq!(b_old["freshness"], "retest");
}

#[tokio::test]
async fn collect_merges_yo_and_e_marker_histories_without_mutating_db() {
    let mut t = common::setup().await;
    let now = vitals_core::timeutils::now_local();
    t.conn
        .execute(
            "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                jiff::civil::date(2026, 1, 10),
                "labs",
                "manual",
                "Тест объём",
                40.0,
                "u1",
                10.0,
                50.0,
                "normal",
                now,
                now
            ],
        )
        .await
        .unwrap();
    t.conn
        .execute(
            "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                jiff::civil::date(2026, 6, 10),
                "labs",
                "manual",
                "Тест объем",
                45.0,
                "u1",
                10.0,
                50.0,
                "normal",
                now,
                now
            ],
        )
        .await
        .unwrap();

    let view = labs_service::collect(&mut t.conn).await.unwrap();
    let markers = view["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1);
    let hist = markers[0]["history"].as_array().unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0]["dateIso"], "2026-01-10");
    assert_eq!(hist[0]["value"], 40.0);
    assert_eq!(hist[1]["dateIso"], "2026-06-10");
    assert_eq!(hist[1]["value"], 45.0);

    // Detail history helper matches the merged series.
    let detail_hist = labs_service::marker_history(&mut t.conn, "Тест объём")
        .await
        .unwrap();
    assert_eq!(detail_hist.len(), 2);

    // Stored DB rows keep their original spelling.
    let raw_names: Vec<String> = t
        .conn
        .query_all("SELECT marker FROM lab_results ORDER BY date", vec![])
        .await
        .unwrap()
        .into_iter()
        .filter_map(|r| r.opt_str("marker"))
        .collect();
    assert_eq!(raw_names, vec!["Тест объём", "Тест объем"]);
}

#[tokio::test]
async fn display_decimals_separates_violated_bounds_and_narrow_ranges() {
    assert_eq!(
        labs_service::display_decimals(3.44, Some(1.0), Some(3.4)),
        2
    );
    assert_eq!(
        labs_service::display_decimals(1.02, Some(1.01), Some(1.04)),
        2
    );
    assert_eq!(
        labs_service::display_decimals(100.4, Some(50.0), Some(100.0)),
        1
    );
    assert_eq!(
        labs_service::display_decimals(50.4, Some(50.5), Some(60.0)),
        1
    );
    assert_eq!(
        labs_service::display_decimals(0.004, Some(0.001), Some(0.003)),
        3
    );
    // Capped at 3 decimal places.
    assert_eq!(
        labs_service::display_decimals(0.0004, Some(0.0001), Some(0.0003)),
        3
    );

    let mut t = common::setup().await;
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "CloseHigh", 3.44)
            .unit("u1")
            .range(Some(1.0), Some(3.4)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "NarrowBand", 1.02)
            .unit("u1")
            .range(Some(1.01), Some(1.04)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(jiff::civil::date(2026, 6, 10), "CloseLarge", 100.4)
            .unit("u1")
            .range(Some(50.0), Some(100.0)),
    )
    .await
    .unwrap();

    let view = labs_service::collect(&mut t.conn).await.unwrap();
    let markers = view["markers"].as_array().unwrap();
    let dec = |name: &str| {
        markers.iter().find(|m| m["name"] == name).unwrap()["decimals"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(dec("CloseHigh"), 2);
    assert_eq!(dec("NarrowBand"), 2);
    assert_eq!(dec("CloseLarge"), 1);
}

#[tokio::test]
async fn classify_marker_category_uses_dictionary_and_remaps_hrt_panel() {
    let cls = |name: &str| labs_service::classify_marker_category(name, None, true).0;
    assert_eq!(cls("Эритроциты"), "blood");
    assert_eq!(cls("Холестерин-ЛПНП"), "lipids");
    assert_eq!(cls("Т4 свободный (пмоль/л)"), "thyroid");
    assert_eq!(cls("ЛГ"), "hormones");
    assert_eq!(cls("Билирубин общий"), "liver_kidney");
    assert_eq!(cls("Ферритин"), "minerals_vitamins");
    assert_eq!(cls("С-реактивный белок"), "inflammation");
    assert_eq!(cls("Эпителий переходный"), "urine");
    assert_eq!(cls("HBsAg"), "infections");
    // Short abbreviations must not match substrings inside unrelated words.
    assert_eq!(cls("Аллерген пыльцы"), "other");
    assert_eq!(cls("Тест4 новый"), "other");
    assert_eq!(cls("Неизвестный показатель"), "other");

    // Stored HRT panel category remaps to hormones when HRT module is disabled.
    assert_eq!(
        labs_service::classify_marker_category("Тестостерон", Some("Панель ГЗТ"), true),
        ("панель гзт".to_string(), "Панель ГЗТ".to_string())
    );
    assert_eq!(
        labs_service::classify_marker_category("Тестостерон", Some("Панель ГЗТ"), false),
        ("hormones".to_string(), "Гормоны".to_string())
    );
    assert_eq!(
        labs_service::classify_marker_category("Эстрадиол", Some("hrt_panel"), false),
        ("hormones".to_string(), "Гормоны".to_string())
    );

    let mut t = common::setup().await;
    labs_service::create_marker(
        &mut t.conn,
        labs_service::MarkerInput {
            name: "MarkerHormone".to_string(),
            category: Some("hrt_panel".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    labs_service::add_result(&mut t.conn, add(day(), "MarkerHormone", 12.0))
        .await
        .unwrap();
    let on = labs_service::collect_with_catalog_opts(&mut t.conn, true)
        .await
        .unwrap();
    let off = labs_service::collect_with_catalog_opts(&mut t.conn, false)
        .await
        .unwrap();
    assert_eq!(on["markers"][0]["groupKey"], "hrt_panel");
    assert_eq!(off["markers"][0]["groupKey"], "hormones");
    assert_eq!(off["markers"][0]["group"], "Гормоны");
}

#[tokio::test]
async fn renamed_and_respelled_markers_keep_one_alert() {
    let mut t = common::setup().await;
    let first = labs_service::add_result(
        &mut t.conn,
        add(day(), "Density", 1.005).range(Some(1.01), Some(1.025)),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        add(day(), "Средний объём", 100.5).range(Some(81.0), Some(100.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    t.conn
        .execute(
            "UPDATE lab_results SET marker = ? WHERE id = ?",
            vitals_core::params!["Relative density", first.id],
        )
        .await
        .unwrap();
    let later = day() + 30.days();
    labs_service::add_result(
        &mut t.conn,
        add(later, "Средний объем", 100.6).range(Some(81.0), Some(100.0)),
    )
    .await
    .unwrap();
    labs_service::refresh_alerts(&mut t.conn, Some(later), None, None)
        .await
        .unwrap();
    let mut entities: Vec<String> = core_alerts::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap()
        .iter()
        .filter(|a| a.str("alert_key").as_deref() == Some(labs_service::OUT_OF_RANGE_KEY))
        .map(|a| a.opt_str("entity_ref").unwrap_or_default())
        .map(|e| e.split(':').next().unwrap_or_default().to_string())
        .collect();
    entities.sort();
    assert_eq!(entities, vec!["Relative density", "Средний объем"]);
}
