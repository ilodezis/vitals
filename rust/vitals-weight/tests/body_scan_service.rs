//! Body-composition scan service tests — normalization, the edit-before-save
//! flow, the weight bridge priority matrix, BIA chart points, history, cascade
//! delete, and the light alerts. Ported from the Python body-scan tests.

mod common;

use common::{active_alerts, d, db, log_source};
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Mutex;
use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::params;
use vitals_weight::body_scan_service as bs;
use vitals_weight::weight_service as ws;

fn day() -> Date {
    d(2026, 6, 10)
}

struct FakeLlm {
    payload: Value,
    image_urls: Mutex<Vec<String>>,
    system: Mutex<Option<String>>,
}

impl FakeLlm {
    fn new(payload: Value) -> Self {
        Self {
            payload,
            image_urls: Mutex::new(Vec::new()),
            system: Mutex::new(None),
        }
    }
}

#[async_trait::async_trait]
impl bs::VisionExtractor for FakeLlm {
    async fn extract_json(
        &self,
        _prompt: &str,
        system: &str,
        image_urls: &[String],
    ) -> CoreResult<Value> {
        *self.system.lock().unwrap() = Some(system.to_string());
        self.image_urls
            .lock()
            .unwrap()
            .extend(image_urls.iter().cloned());
        Ok(self.payload.clone())
    }
}

// ── Extraction ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn extract_from_image_sends_a_data_url_and_the_system_prompt() {
    let llm = FakeLlm::new(json!({"device": "InBody 770", "metrics": []}));
    let extracted = bs::extract_from_file(b"\x89PNG\r\n\x1a\n-fake", &llm, "image/png", None)
        .await
        .unwrap();
    assert_eq!(extracted["device"], "InBody 770");
    let urls = llm.image_urls.lock().unwrap();
    assert!(urls[0].starts_with("data:image/png;base64,"));
    assert!(llm
        .system
        .lock()
        .unwrap()
        .as_deref()
        .unwrap()
        .contains("JSON"));
}

#[tokio::test]
async fn extract_with_urls_supports_pre_rendered_pdf_pages() {
    let llm = FakeLlm::new(json!({"metrics": []}));
    let urls = vec![
        "data:image/png;base64,page-1".to_string(),
        "data:image/png;base64,page-2".to_string(),
    ];
    bs::extract_with_urls(&llm, &urls).await.unwrap();
    assert_eq!(llm.image_urls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn extract_from_pdf_without_rendered_pages_is_a_validation_error() {
    let llm = FakeLlm::new(json!({"metrics": []}));
    let err = bs::extract_from_file(b"%PDF-1.4", &llm, "application/pdf", Some("scan.pdf"))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
}

// ── Normalization ─────────────────────────────────────────────────────────────

#[test]
fn normalize_extracted_maps_and_drops_invalid() {
    let rows = bs::normalize_extracted(&json!({
        "metrics": [
            {"label": "Процент жира", "value": 18.5, "unit": "%"},
            {"label": "", "value": 5},
            {"label": "Белок", "value": null},
            {"label": "Неизвестная метрика X", "value": 3}
        ]
    }));
    assert!(rows.iter().any(|r| r["metric_key"] == "body_fat_pct"));
    assert_eq!(rows.len(), 2);
    let unknown = rows
        .iter()
        .find(|r| r["category"].as_str() == Some("other"))
        .expect("unknown metric captured");
    assert_eq!(unknown["value"].as_f64(), Some(3.0));
}

#[test]
fn normalize_extracted_empty() {
    assert!(bs::normalize_extracted(&json!({})).is_empty());
}

#[test]
fn segmental_rows_are_filed_by_what_they_measure() {
    let extracted = json!({
        "date": "2026-03-01",
        "metrics": [
            {"label": "Weight", "value": 90.0, "unit": null, "ref_low": 60, "ref_high": 80},
            {"label": "Weight", "value": 90.0, "unit": "kg"},
            {"label": "Segmental Lean Analysis", "value": 3.9, "unit": "kg", "segment": "right_arm"},
            {"label": "Segmental Lean Analysis", "value": 101.0, "unit": "%", "segment": "right_arm"},
            {"label": "Segmental Fat Analysis", "value": 2.0, "unit": "kg", "segment": "right_arm"},
            {"label": "Segmental Fat Analysis", "value": 250.0, "unit": "%", "segment": "right_arm"},
            {"label": "ECW/TBW", "value": 0.37, "unit": null, "segment": "right_arm"},
            {"label": "Z(Ω) 50 kHz", "value": 290.0, "unit": null, "segment": "right_arm"}
        ]
    });
    let rows = bs::normalize_extracted(&extracted);
    assert_eq!(rows.len(), 7);
    let find = |key: &str, segment: Option<&str>| -> &Value {
        rows.iter()
            .find(|r| r["metric_key"].as_str() == Some(key) && r["segment"].as_str() == segment)
            .unwrap_or_else(|| panic!("missing {key}:{segment:?}"))
    };
    let weight = find("weight", None);
    assert_eq!(weight["unit"], "kg");
    assert_eq!(
        (weight["ref_low"].as_f64(), weight["ref_high"].as_f64()),
        (Some(60.0), Some(80.0))
    );
    assert_eq!(find("segmental_lean", Some("right_arm"))["value"], 3.9);
    assert_eq!(
        find("segmental_lean_pct", Some("right_arm"))["value"],
        101.0
    );
    assert_eq!(find("segmental_fat", Some("right_arm"))["value"], 2.0);
    assert_eq!(find("segmental_fat_pct", Some("right_arm"))["value"], 250.0);
    assert_eq!(
        find("segmental_ecw_ratio", Some("right_arm"))["value"],
        0.37
    );
    assert_eq!(
        find("segmental_impedance_50khz", Some("right_arm"))["value"],
        290.0
    );

    for key in [
        "weight",
        "segmental_lean",
        "segmental_lean_pct",
        "segmental_fat",
        "segmental_fat_pct",
        "segmental_ecw_ratio",
        "segmental_impedance_50khz",
    ] {
        let units: Vec<Option<&str>> = rows
            .iter()
            .filter(|r| r["metric_key"].as_str() == Some(key))
            .map(|r| r["unit"].as_str())
            .collect();
        assert!(
            units.windows(2).all(|w| w[0] == w[1]),
            "mixed units for {key}: {units:?}"
        );
    }
}

#[test]
fn rows_that_disagree_are_both_kept() {
    let rows = bs::dedupe_rows(&[
        json!({"metric_key": "weight", "segment": null, "value": 90.0, "unit": "kg", "ref_low": null, "ref_high": null}),
        json!({"metric_key": "weight", "segment": null, "value": 91.0, "unit": "kg", "ref_low": null, "ref_high": null}),
    ]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["value"], 90.0);
    assert_eq!(rows[1]["value"], 91.0);
}

// ── save_scan: rows, categories, raw stamp ────────────────────────────────────

#[tokio::test]
async fn save_scan_creates_metrics_with_categories() {
    let (_db, mut conn) = db().await;
    let scan = bs::save_scan(
        &mut conn,
        day(),
        Some("InBody 770"),
        None,
        None,
        &[
            json!({"label": "Процент жира", "value": 18.5, "unit": "%"}),
            json!({"label": "Скелетно-мышечная масса", "value": 34.2, "unit": "кг"}),
            json!({"label": "Segmental Lean Analysis", "value": 3.1, "unit": "кг", "segment": "right_arm"}),
            json!({"label": "Вес", "value": 71.5, "unit": "кг"}),
        ],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();

    let full = bs::get_scan(&mut conn, scan.id)
        .await
        .unwrap()
        .expect("scan");
    let by_key: std::collections::HashMap<&str, &bs::BodyScanMetric> = full
        .metrics
        .iter()
        .map(|m| (m.metric_key.as_str(), m))
        .collect();
    assert_eq!(by_key["body_fat_pct"].category, "composition");
    assert_eq!(by_key["skeletal_muscle_mass"].value, 34.2);
    let seg = by_key["segmental_lean"];
    assert_eq!(seg.segment.as_deref(), Some("right_arm"));
    assert_eq!(seg.category, "segmental");
}

#[tokio::test]
async fn save_scan_raw_payload_is_preserved_against_edits() {
    let (_db, mut conn) = db().await;
    let extracted = json!({
        "date": day().to_string(),
        "device": "МедАсс",
        "metrics": [{"label": "Процент жира", "value": 99.9}]
    });
    let raw = vitals_core::raw_payload_service::upsert_raw_payload(
        &mut conn,
        "body_comp",
        "body_scan",
        "k1",
        extracted,
    )
    .await
    .unwrap();
    let raw_id = raw.int("id").unwrap();
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        Some(raw_id),
        &[json!({"label": "Процент жира", "value": 18.5})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();

    let latest = bs::latest_scan(&mut conn).await.unwrap().expect("scan");
    assert_eq!(latest.metrics[0].value, 18.5);
    let raw_row = conn
        .query_one("SELECT * FROM raw_payloads WHERE id = ?", params![raw_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        raw_row.json("payload").unwrap()["metrics"][0]["value"],
        99.9
    );
    assert!(raw_row.opt_datetime("processed_at").is_some());
}

// ── Weight bridge priority ────────────────────────────────────────────────────

#[tokio::test]
async fn scan_weight_supersedes_garmin() {
    let (_db, mut conn) = db().await;
    log_source(&mut conn, day(), 70.0, "garmin_api").await;
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[json!({"label": "Вес", "value": 71.5})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();

    let active = ws::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (active.source.as_str(), active.weight_kg),
        ("body_scan", 71.5)
    );
    let rows = conn
        .query_all(
            "SELECT * FROM weight_logs WHERE date = ? ORDER BY id",
            params![day()],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    let garmin = rows
        .iter()
        .find(|r| r.str("source").as_deref() == Some("garmin_api"))
        .unwrap();
    assert_eq!(garmin.opt_bool("superseded"), Some(true));
}

#[tokio::test]
async fn garmin_never_supersedes_a_scan() {
    let (_db, mut conn) = db().await;
    let day2 = day() + 7.days();
    bs::save_scan(
        &mut conn,
        day2,
        None,
        None,
        None,
        &[json!({"label": "Вес", "value": 80.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    log_source(&mut conn, day2, 79.0, "garmin_api").await;
    let active = ws::get_active_weight(&mut conn, day2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (active.source.as_str(), active.weight_kg),
        ("body_scan", 80.0)
    );
}

// ── BIA chart points + metric history + picklist ─────────────────────────────

#[tokio::test]
async fn bia_chart_points_and_metric_history() {
    let (_db, mut conn) = db().await;
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[
            json!({"label": "Процент жира", "value": 18.5}),
            json!({"label": "Вес", "value": 80.0}),
            json!({"label": "Безжировая масса", "value": 65.2}),
        ],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    let day2 = day() + 7.days();
    bs::save_scan(
        &mut conn,
        day2,
        None,
        None,
        None,
        &[json!({"label": "Фазовый угол", "value": 6.1})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::save_scan(
        &mut conn,
        day2 + 7.days(),
        None,
        None,
        None,
        &[json!({"label": "Фазовый угол", "value": 6.4})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();

    let pts = bs::bia_chart_points(&mut conn).await.unwrap();
    assert_eq!(
        pts["bf"],
        json!([{"date": day().to_string(), "value": 18.5}])
    );
    assert_eq!(
        pts["lbm"],
        json!([{"date": day().to_string(), "value": 65.2}])
    );
    let hist = bs::metric_history(&mut conn, "phase_angle", None, None, None)
        .await
        .unwrap();
    let values: Vec<f64> = hist.iter().map(|h| h["value"].as_f64().unwrap()).collect();
    assert_eq!(values, vec![6.1, 6.4]);
    let dates: Vec<&str> = hist.iter().map(|h| h["date"].as_str().unwrap()).collect();
    assert_eq!(dates, vec![day2.to_string(), (day2 + 7.days()).to_string()]);
}

#[tokio::test]
async fn available_metrics_lists_whole_body_and_segmental_pairs() {
    let (_db, mut conn) = db().await;
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[
            json!({"label": "Вес", "value": 80.0}),
            json!({"label": "Segmental Lean Analysis", "value": 3.9, "unit": "кг", "segment": "right_arm"}),
        ],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    let metrics_en = bs::available_metrics(&mut conn).await.unwrap();
    assert!(metrics_en.iter().any(|m| m["value"] == "weight"));
    let segmented_en = metrics_en
        .iter()
        .find(|m| m["value"] == "segmental_lean:right_arm")
        .expect("segmental metric");
    assert_eq!(segmented_en["label"], "Segmental Lean — right_arm");

    let metrics_ru =
        vitals_core::i18n::with_lang("ru".to_string(), bs::available_metrics(&mut conn))
            .await
            .unwrap();
    let segmented_ru = metrics_ru
        .iter()
        .find(|m| m["value"] == "segmental_lean:right_arm")
        .expect("segmental metric ru");
    assert_eq!(segmented_ru["label"], "Мышцы по сегментам — правая рука");
}

// ── Cascade delete / ingest ──────────────────────────────────────────────────

#[tokio::test]
async fn delete_scan_removes_metrics() {
    let (_db, mut conn) = db().await;
    let scan = bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[json!({"label": "Белок", "value": 10.2})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    assert!(bs::delete_scan(&mut conn, scan.id).await.unwrap());
    assert!(bs::get_scan(&mut conn, scan.id).await.unwrap().is_none());
    let remaining = conn
        .query_all(
            "SELECT * FROM body_scan_metrics WHERE scan_id = ?",
            params![scan.id],
        )
        .await
        .unwrap();
    assert!(remaining.is_empty());
    assert!(!bs::delete_scan(&mut conn, scan.id).await.unwrap());
}

#[tokio::test]
async fn ingest_extracted_stores_raw_and_scan() {
    let (_db, mut conn) = db().await;
    let extracted = json!({
        "date": day().to_string(),
        "device": "МедАсс",
        "metrics": [{"label": "Белок", "value": 10.2, "unit": "кг"}]
    });
    let scan = bs::ingest_extracted(&mut conn, &extracted, Some("f1"), None)
        .await
        .unwrap();
    let full = bs::get_scan(&mut conn, scan.id).await.unwrap().unwrap();
    assert_eq!(full.device.as_deref(), Some("МедАсс"));
    assert_eq!(full.metrics.len(), 1);
    let raw = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params!["f1"],
        )
        .await
        .unwrap()
        .expect("raw payload");
    assert!(raw.opt_datetime("processed_at").is_some());
}

// ── Lights alerts ────────────────────────────────────────────────────────────

#[tokio::test]
async fn visceral_alert_raises_then_a_later_in_range_scan_resolves_it() {
    let (_db, mut conn) = db().await;
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[json!({"label": "Площадь висцерального жира", "value": 120.0, "unit": "см²", "ref_high": 100.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    let active = active_alerts(&mut conn, "body_comp").await;
    assert_eq!(active.len(), 1);
    assert_eq!(
        active[0].str("alert_key").as_deref(),
        Some(bs::VISCERAL_ALERT_KEY)
    );
    assert!(active[0].str("message").unwrap().contains("Visceral fat"));

    let day2 = day() + 7.days();
    bs::save_scan(
        &mut conn,
        day2,
        None,
        None,
        None,
        &[json!({"label": "Площадь висцерального жира", "value": 80.0, "unit": "см²", "ref_high": 100.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    assert!(active_alerts(&mut conn, "body_comp").await.is_empty());
}

#[tokio::test]
async fn dismissed_visceral_alert_stays_hidden_until_a_new_scan() {
    let (_db, mut conn) = db().await;
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[json!({"label": "Площадь висцерального жира", "value": 120.0, "unit": "см²", "ref_high": 100.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    let active = active_alerts(&mut conn, "body_comp").await;
    let alert_id = active[0].int("id").unwrap();
    alerts_service::resolve_alert(&mut conn, alert_id)
        .await
        .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    assert!(active_alerts(&mut conn, "body_comp").await.is_empty());

    // Next day, same scan: still hidden.
    bs::refresh_alerts(&mut conn).await.unwrap();
    assert!(active_alerts(&mut conn, "body_comp").await.is_empty());

    // A new out-of-range scan raises a fresh alert.
    bs::save_scan(
        &mut conn,
        day() + 7.days(),
        None,
        None,
        None,
        &[json!({"label": "Площадь висцерального жира", "value": 130.0, "unit": "см²", "ref_high": 100.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    let active = active_alerts(&mut conn, "body_comp").await;
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(bs::VISCERAL_ALERT_KEY)));
}

#[tokio::test]
async fn phase_angle_alert_raises_and_resolves() {
    let (_db, mut conn) = db().await;
    bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[json!({"label": "Фазовый угол", "value": 5.0, "ref_low": 6.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    let active = active_alerts(&mut conn, "body_comp").await;
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(bs::PHASE_ALERT_KEY)));

    bs::save_scan(
        &mut conn,
        day() + 1.day(),
        None,
        None,
        None,
        &[json!({"label": "Фазовый угол", "value": 6.2, "ref_low": 6.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    bs::refresh_alerts(&mut conn).await.unwrap();
    assert!(!active_alerts(&mut conn, "body_comp")
        .await
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(bs::PHASE_ALERT_KEY)));
}

#[tokio::test]
async fn save_scan_with_implausible_bridged_weight_fails_cleanly() {
    let (_db, mut conn) = db().await;
    let err = bs::save_scan(
        &mut conn,
        day(),
        None,
        None,
        None,
        &[json!({"label": "Вес", "value": 900.0})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
    // The scan row itself is flushed before the weight bridge, exactly like the
    // Python service; callers own the transaction and roll back on the error.
}
