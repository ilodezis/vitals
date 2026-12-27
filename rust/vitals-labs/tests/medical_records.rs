//! SQLite in-memory tests for medical_records CRUD, search/filtering,
//! nearby_labs_count, and file attachment management.

mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::json;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::CoreError;
use vitals_core::raw_payload_service;
use vitals_labs::labs_service::{self, NewLabResult};
use vitals_labs::records_service;
use vitals_labs::records_types::{
    DeletedRecordFile, NewMedicalRecord, NewRecordFile, RecordListFilter, UpdateMedicalRecord,
};

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

#[tokio::test]
async fn create_and_get_record_with_files_and_raw_payload_marking() {
    let mut t = common::setup().await;
    let raw = raw_payload_service::upsert_raw_payload(
        &mut t.conn,
        "medical",
        "doc_parser",
        "medical/upload-1.pdf",
        json!({"doc_type": "record", "record": {"kind": "consultation"}}),
    )
    .await
    .unwrap();
    let raw_id = raw.int("id").unwrap();
    assert!(raw.opt_datetime("processed_at").is_none());

    let mut input = NewMedicalRecord::new(d(2026, 6, 15), "consultation", "  Cardiology consult  ");
    input.specialty = Some("  Cardiology ".to_string());
    input.doctor = Some("Dr. House".to_string());
    input.clinic = Some("Central Clinic".to_string());
    input.summary = Some("Normal sinus rhythm".to_string());
    input.findings = Some("BP 120/80, ECG normal".to_string());
    input.recommendations = Some("Repeat lipid panel in 3 months".to_string());
    input.body = Some("Full clinical notes text here".to_string());
    input.follow_up_date = Some(d(2026, 9, 15));
    input.raw_payload_id = Some(raw_id);
    input.source = Some("doc_parser".to_string());
    input.files = vec![
        NewRecordFile {
            file_key: "medical/f2.pdf".to_string(),
            original_name: Some("scan-page-2.pdf".to_string()),
            mime_type: "application/pdf".to_string(),
            size_bytes: 2048,
            page_count: 3,
            sort_order: Some(5),
        },
        NewRecordFile {
            file_key: "medical/f1.jpg".to_string(),
            original_name: Some("scan-page-1.jpg".to_string()),
            mime_type: "image/jpeg".to_string(),
            size_bytes: 1024,
            page_count: 1,
            sort_order: Some(1),
        },
    ];

    let created = records_service::create_record(&mut t.conn, input)
        .await
        .unwrap();
    assert_eq!(created.title, "Cardiology consult");
    assert_eq!(created.kind, "consultation");
    assert_eq!(created.specialty.as_deref(), Some("Cardiology"));
    assert_eq!(created.doctor.as_deref(), Some("Dr. House"));
    assert_eq!(created.clinic.as_deref(), Some("Central Clinic"));
    assert_eq!(created.summary.as_deref(), Some("Normal sinus rhythm"));
    assert_eq!(created.findings.as_deref(), Some("BP 120/80, ECG normal"));
    assert_eq!(
        created.recommendations.as_deref(),
        Some("Repeat lipid panel in 3 months")
    );
    assert_eq!(
        created.body.as_deref(),
        Some("Full clinical notes text here")
    );
    assert_eq!(created.follow_up_date, Some(d(2026, 9, 15)));
    assert_eq!(created.raw_payload_id, Some(raw_id));
    assert_eq!(created.domain, "medical");
    assert_eq!(created.source, "doc_parser");
    assert_eq!(created.nearby_labs_count, 0);
    assert_eq!(created.files.len(), 2);
    // Ordered by sort_order ASC, id ASC.
    assert_eq!(created.files[0].file_key, "medical/f1.jpg");
    assert_eq!(created.files[0].sort_order, 1);
    assert_eq!(created.files[1].file_key, "medical/f2.pdf");
    assert_eq!(created.files[1].page_count, 3);
    assert_eq!(created.files[1].sort_order, 5);

    // Raw payload is marked processed.
    let updated_raw = raw_payload_service::find_raw_payload(
        &mut t.conn,
        "medical",
        "doc_parser",
        "medical/upload-1.pdf",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(updated_raw.opt_datetime("processed_at").is_some());

    // Missing record returns None.
    assert!(records_service::get_record(&mut t.conn, 999999)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_record_validates_kind_title_source_and_files() {
    let mut t = common::setup().await;

    let bad_kind = NewMedicalRecord::new(d(2026, 6, 15), "unknown_kind", "Valid Title");
    assert!(matches!(
        records_service::create_record(&mut t.conn, bad_kind).await,
        Err(CoreError::Validation(_))
    ));

    let empty_title = NewMedicalRecord::new(d(2026, 6, 15), "other", "   ");
    assert!(matches!(
        records_service::create_record(&mut t.conn, empty_title).await,
        Err(CoreError::Validation(_))
    ));

    let too_long_title = NewMedicalRecord::new(d(2026, 6, 15), "other", "a".repeat(201));
    assert!(matches!(
        records_service::create_record(&mut t.conn, too_long_title).await,
        Err(CoreError::Validation(_))
    ));

    let max_title = NewMedicalRecord::new(d(2026, 6, 15), "other", "a".repeat(200));
    assert!(records_service::create_record(&mut t.conn, max_title)
        .await
        .is_ok());

    let mut bad_source = NewMedicalRecord::new(d(2026, 6, 15), "other", "Source test");
    bad_source.source = Some("not_a_source".to_string());
    assert!(matches!(
        records_service::create_record(&mut t.conn, bad_source).await,
        Err(CoreError::Validation(_))
    ));

    let mut bad_file = NewMedicalRecord::new(d(2026, 6, 15), "imaging", "MRI Spine");
    bad_file.files = vec![NewRecordFile {
        file_key: "medical/x.pdf".to_string(),
        original_name: None,
        mime_type: "application/pdf".to_string(),
        size_bytes: 100,
        page_count: 0,
        sort_order: None,
    }];
    assert!(matches!(
        records_service::create_record(&mut t.conn, bad_file).await,
        Err(CoreError::Validation(_))
    ));

    // Only the valid max_title record exists in DB (failed file validation did not insert a record).
    let list = records_service::list_records(&mut t.conn, RecordListFilter::default())
        .await
        .unwrap();
    assert_eq!(list.total, 1);
}

#[tokio::test]
async fn get_record_counts_nearby_labs_within_three_day_window() {
    let mut t = common::setup().await;
    let center = d(2026, 6, 15);

    // Outside window (-4 days)
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(center - 4.days(), "TSH", 2.0),
    )
    .await
    .unwrap();
    // Inside window (-3 days, exact day, +3 days x2)
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(center - 3.days(), "Ferritin", 90.0),
    )
    .await
    .unwrap();
    labs_service::add_result(&mut t.conn, NewLabResult::new(center, "ALT", 24.0))
        .await
        .unwrap();
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(center + 3.days(), "AST", 21.0),
    )
    .await
    .unwrap();
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(center + 3.days(), "Glucose", 4.9),
    )
    .await
    .unwrap();
    // Outside window (+4 days)
    labs_service::add_result(
        &mut t.conn,
        NewLabResult::new(center + 4.days(), "Insulin", 7.1),
    )
    .await
    .unwrap();

    let rec = records_service::create_record(
        &mut t.conn,
        NewMedicalRecord::new(center, "consultation", "Endocrinology visit"),
    )
    .await
    .unwrap();
    assert_eq!(rec.nearby_labs_count, 4);

    let fetched = records_service::get_record(&mut t.conn, rec.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.nearby_labs_count, 4);
}

#[tokio::test]
async fn list_records_supports_filters_unicode_search_pagination_and_facets() {
    let mut t = common::setup().await;

    let mut r1 = NewMedicalRecord::new(d(2026, 5, 10), "imaging", "МРТ поясничного отдела");
    r1.specialty = Some("Неврология".to_string());
    r1.doctor = Some("Иванов А.А.".to_string());
    r1.clinic = Some("МедЦентр".to_string());
    r1.findings = Some("Протрузия диска L4-L5".to_string());
    r1.body = Some("Подробное описание исследования позвоночника".to_string());
    r1.files = vec![
        NewRecordFile::new("medical/mri1.pdf", "application/pdf", 5000),
        NewRecordFile::new("medical/mri2.jpg", "image/jpeg", 2000),
    ];
    let rec1 = records_service::create_record(&mut t.conn, r1)
        .await
        .unwrap();

    let mut r2 = NewMedicalRecord::new(d(2026, 6, 1), "consultation", "Cardiology checkup");
    r2.specialty = Some("Cardiology".to_string());
    r2.doctor = Some("Dr. Smith".to_string());
    r2.summary = Some("Mild sinus bradycardia".to_string());
    r2.recommendations = Some("Continue magnesium supplementation".to_string());
    let rec2 = records_service::create_record(&mut t.conn, r2)
        .await
        .unwrap();

    let mut r3 = NewMedicalRecord::new(d(2026, 6, 1), "prescription", "Vitamin D prescription");
    r3.specialty = Some("Cardiology".to_string());
    r3.clinic = Some("Heart Institute".to_string());
    let rec3 = records_service::create_record(&mut t.conn, r3)
        .await
        .unwrap();

    // Default listing: sorted date DESC, id DESC; files_count populated; facets archive-wide.
    let all = records_service::list_records(&mut t.conn, RecordListFilter::default())
        .await
        .unwrap();
    assert_eq!(all.total, 3);
    assert_eq!(
        all.items.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![rec3.id, rec2.id, rec1.id]
    );
    assert_eq!(all.items[2].files_count, 2);
    assert_eq!(all.items[0].files_count, 0);
    assert_eq!(all.specialties, vec!["Cardiology", "Неврология"]);
    assert_eq!(all.kind_counts.get("imaging"), Some(&1));
    assert_eq!(all.kind_counts.get("consultation"), Some(&1));
    assert_eq!(all.kind_counts.get("prescription"), Some(&1));

    // Kind filter keeps full archive facets while filtering items + total.
    let by_kind = records_service::list_records(
        &mut t.conn,
        RecordListFilter {
            kind: Some("imaging".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(by_kind.total, 1);
    assert_eq!(by_kind.items[0].id, rec1.id);
    assert_eq!(by_kind.kind_counts.len(), 3);

    // Specialty filter works case-insensitively on Cyrillic too.
    let by_spec = records_service::list_records(
        &mut t.conn,
        RecordListFilter {
            specialty: Some("неврология".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(by_spec.total, 1);
    assert_eq!(by_spec.items[0].id, rec1.id);

    // Query matches across body (even though body is omitted from list item), Cyrillic case-insensitive.
    let q_body = records_service::list_records(
        &mut t.conn,
        RecordListFilter {
            query: Some("ПОЗВОНОЧНИКА".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(q_body.total, 1);
    assert_eq!(q_body.items[0].id, rec1.id);

    // Query matches across recommendations, doctor, clinic, summary, findings.
    for (needle, expected_id) in [
        ("magnesium", rec2.id),
        ("dr. smith", rec2.id),
        ("heart institute", rec3.id),
        ("bradycardia", rec2.id),
        ("протрузия", rec1.id),
    ] {
        let res = records_service::list_records(
            &mut t.conn,
            RecordListFilter {
                query: Some(needle.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(res.total, 1, "query {needle:?}");
        assert_eq!(res.items[0].id, expected_id, "query {needle:?}");
    }

    // Inclusive date range filter + pagination.
    let ranged = records_service::list_records(
        &mut t.conn,
        RecordListFilter {
            start_date: Some(d(2026, 6, 1)),
            end_date: Some(d(2026, 6, 1)),
            limit: Some(1),
            offset: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(ranged.total, 2);
    assert_eq!(ranged.items.len(), 1);
    assert_eq!(ranged.items[0].id, rec2.id);
}

#[tokio::test]
async fn update_record_supports_partial_updates_and_explicit_clearing() {
    let mut t = common::setup().await;
    let mut input = NewMedicalRecord::new(d(2026, 6, 10), "consultation", "Initial title");
    input.specialty = Some("Dermatology".to_string());
    input.doctor = Some("Dr. Lee".to_string());
    input.clinic = Some("Skin Care".to_string());
    input.summary = Some("Initial summary".to_string());
    input.findings = Some("Clear skin".to_string());
    input.recommendations = Some("SPF 50".to_string());
    input.body = Some("Detailed visit text".to_string());
    input.follow_up_date = Some(d(2026, 12, 10));

    let created = records_service::create_record(&mut t.conn, input)
        .await
        .unwrap();

    // Partial update: change title and kind, clear doctor and follow_up_date, leave the rest.
    let updated = records_service::update_record(
        &mut t.conn,
        created.id,
        UpdateMedicalRecord {
            title: Some("Updated title".to_string()),
            kind: Some("discharge".to_string()),
            doctor: Some(None),
            follow_up_date: Some(None),
            body: Some(Some("Revised body".to_string())),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(updated.title, "Updated title");
    assert_eq!(updated.kind, "discharge");
    assert_eq!(updated.specialty.as_deref(), Some("Dermatology"));
    assert_eq!(updated.doctor, None);
    assert_eq!(updated.clinic.as_deref(), Some("Skin Care"));
    assert_eq!(updated.summary.as_deref(), Some("Initial summary"));
    assert_eq!(updated.findings.as_deref(), Some("Clear skin"));
    assert_eq!(updated.recommendations.as_deref(), Some("SPF 50"));
    assert_eq!(updated.body.as_deref(), Some("Revised body"));
    assert_eq!(updated.follow_up_date, None);

    // Invalid kind or blank title fails validation.
    assert!(matches!(
        records_service::update_record(
            &mut t.conn,
            created.id,
            UpdateMedicalRecord {
                kind: Some("bogus".to_string()),
                ..Default::default()
            },
        )
        .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        records_service::update_record(
            &mut t.conn,
            created.id,
            UpdateMedicalRecord {
                title: Some("   ".to_string()),
                ..Default::default()
            },
        )
        .await,
        Err(CoreError::Validation(_))
    ));

    // Unknown record returns None.
    assert!(records_service::update_record(
        &mut t.conn,
        987654,
        UpdateMedicalRecord {
            title: Some("Nope".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .is_none());
}

#[tokio::test]
async fn delete_record_returns_attached_files_and_file_ops_stay_scoped() {
    let mut t = common::setup().await;
    let rec_a = records_service::create_record(
        &mut t.conn,
        NewMedicalRecord::new(d(2026, 6, 10), "imaging", "Ultrasound"),
    )
    .await
    .unwrap();
    let rec_b = records_service::create_record(
        &mut t.conn,
        NewMedicalRecord::new(d(2026, 6, 11), "certificate", "Fitness cert"),
    )
    .await
    .unwrap();

    // Add files sequentially and verify auto sort_order increments.
    let first_batch = records_service::add_record_files(
        &mut t.conn,
        rec_a.id,
        &[
            NewRecordFile {
                file_key: "medical/a1.pdf".to_string(),
                original_name: Some("report.pdf".to_string()),
                mime_type: "application/pdf".to_string(),
                size_bytes: 10_000,
                page_count: 4,
                sort_order: None,
            },
            NewRecordFile {
                file_key: "medical/a2.jpg".to_string(),
                original_name: None,
                mime_type: "image/jpeg".to_string(),
                size_bytes: 3_000,
                page_count: 1,
                sort_order: None,
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(first_batch.len(), 2);
    assert_eq!(first_batch[0].sort_order, 0);
    assert_eq!(first_batch[1].sort_order, 1);

    let second_batch = records_service::add_record_files(
        &mut t.conn,
        rec_a.id,
        &[NewRecordFile::new("medical/a3.png", "image/png", 1500)],
    )
    .await
    .unwrap();
    assert_eq!(second_batch[0].sort_order, 2);

    // Adding files to a missing record returns NotFound.
    assert!(matches!(
        records_service::add_record_files(
            &mut t.conn,
            999_999,
            &[NewRecordFile::new("medical/x.png", "image/png", 10)],
        )
        .await,
        Err(CoreError::NotFound(_))
    ));

    // Scoping check: rec_b cannot read or delete rec_a's file.
    assert!(
        records_service::get_record_file(&mut t.conn, rec_b.id, first_batch[0].id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        records_service::delete_record_file(&mut t.conn, rec_b.id, first_batch[0].id)
            .await
            .unwrap()
            .is_none()
    );

    // Delete single file from rec_a.
    let deleted_one = records_service::delete_record_file(&mut t.conn, rec_a.id, first_batch[1].id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        deleted_one,
        DeletedRecordFile {
            file_key: "medical/a2.jpg".to_string(),
            page_count: 1,
        }
    );
    assert!(
        records_service::delete_record_file(&mut t.conn, rec_a.id, first_batch[1].id)
            .await
            .unwrap()
            .is_none()
    );

    // Delete rec_a returns remaining attached files in order and cascades.
    let deleted_all = records_service::delete_record(&mut t.conn, rec_a.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        deleted_all,
        vec![
            DeletedRecordFile {
                file_key: "medical/a1.pdf".to_string(),
                page_count: 4,
            },
            DeletedRecordFile {
                file_key: "medical/a3.png".to_string(),
                page_count: 1,
            },
        ]
    );
    assert!(records_service::delete_record(&mut t.conn, rec_a.id)
        .await
        .unwrap()
        .is_none());
    assert!(records_service::get_record(&mut t.conn, rec_a.id)
        .await
        .unwrap()
        .is_none());

    // Record without files returns Some(empty vec).
    let deleted_empty = records_service::delete_record(&mut t.conn, rec_b.id)
        .await
        .unwrap()
        .unwrap();
    assert!(deleted_empty.is_empty());
}
