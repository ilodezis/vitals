//! Labs, genetics & medical records domain crate: labs_service,
//! genetics_service, genetics_vcf, records_service, doc_extract.

pub mod doc_extract;
pub mod genetics_import;
pub mod genetics_service;
pub mod genetics_types;
pub mod genetics_vcf;
pub mod labs_alerts;
pub mod labs_catalog;
pub mod labs_collect;
pub mod labs_data;
pub mod labs_extract;
pub mod labs_ingest;
pub mod labs_logic;
pub mod labs_results;
pub mod labs_service;
pub mod labs_types;
pub mod models;
pub mod records_service;
pub mod records_types;
pub mod vision_support;

pub use doc_extract::{
    extract_document_from_file, extract_document_with_urls, extract_user_prompt,
    parse_medical_upload, parse_medical_upload_with_vision, reject_medical_upload, DocType,
    EnrichedLabRow, ExtractHint, ExtractedFollowUp, ExtractedLabPreview, ExtractedRecordPreview,
    MedicalUploadPreview, UNIFIED_EXTRACT_SYSTEM,
};
pub use genetics_service::{
    add_variant, collect as collect_genetics, delete_variant, list_variants,
    list_variants_filtered, resolve_variants, summary as genetics_summary, upsert_by_rsid,
};
pub use genetics_types::{NewGeneticVariant, ReparseStats, UpsertVariant, VcfImportResult};
pub use labs_service::{
    add_result, compute_flag, normalize_marker, refresh_alerts, resolve_latest,
};
pub use records_service::{
    add_record_files, create_record, delete_record, delete_record_file, get_record,
    get_record_file, list_records, update_record,
};
pub use records_types::{
    DeletedRecordFile, MedicalRecordDetail, MedicalRecordFile, MedicalRecordListItem,
    NewMedicalRecord, NewRecordFile, RecordListFilter, RecordListResult, UpdateMedicalRecord,
};
