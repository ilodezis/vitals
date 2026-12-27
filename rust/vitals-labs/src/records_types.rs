//! Public domain types and input/output bundles for medical records.

use std::collections::BTreeMap;

use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use vitals_core::db::{DbRow, DbRowHelpers};
use vitals_core::errors::{CoreError, CoreResult};

pub const DEFAULT_RECORD_LIMIT: i64 = 50;
pub const MAX_RECORD_LIMIT: i64 = 500;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_SPECIALTY_CHARS: usize = 64;
pub const MAX_DOCTOR_CHARS: usize = 128;
pub const MAX_CLINIC_CHARS: usize = 128;
pub const MAX_FILE_KEY_CHARS: usize = 512;
pub const MAX_ORIGINAL_NAME_CHARS: usize = 255;
pub const MAX_MIME_TYPE_CHARS: usize = 96;
pub const NEARBY_LABS_WINDOW_DAYS: i64 = 3;

fn default_page_count() -> i64 {
    1
}

/// Stored attachment belonging to a medical record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MedicalRecordFile {
    pub id: i64,
    pub record_id: i64,
    pub file_key: String,
    pub original_name: Option<String>,
    pub mime_type: String,
    pub size_bytes: i64,
    pub page_count: i64,
    pub sort_order: i64,
    pub created_at: Option<DateTime>,
}

/// Input payload for attaching a stored file to a medical record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NewRecordFile {
    pub file_key: String,
    #[serde(default)]
    pub original_name: Option<String>,
    pub mime_type: String,
    pub size_bytes: i64,
    #[serde(default = "default_page_count")]
    pub page_count: i64,
    #[serde(default)]
    pub sort_order: Option<i64>,
}

impl NewRecordFile {
    pub fn new(file_key: impl Into<String>, mime_type: impl Into<String>, size_bytes: i64) -> Self {
        Self {
            file_key: file_key.into(),
            original_name: None,
            mime_type: mime_type.into(),
            size_bytes,
            page_count: 1,
            sort_order: None,
        }
    }
}

/// Metadata returned when record file rows are deleted so callers can remove
/// the underlying storage files and derivatives after the transaction commits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletedRecordFile {
    pub file_key: String,
    pub page_count: i64,
}

/// Full medical record detail including ordered attachments and nearby lab count.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MedicalRecordDetail {
    pub id: i64,
    pub date: Date,
    pub kind: String,
    pub title: String,
    pub specialty: Option<String>,
    pub doctor: Option<String>,
    pub clinic: Option<String>,
    pub summary: Option<String>,
    pub findings: Option<String>,
    pub recommendations: Option<String>,
    pub body: Option<String>,
    pub follow_up_date: Option<Date>,
    pub raw_payload_id: Option<i64>,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
    pub files: Vec<MedicalRecordFile>,
    pub nearby_labs_count: i64,
}

/// Compact medical record item for list views (omits full `body`, includes `files_count`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MedicalRecordListItem {
    pub id: i64,
    pub date: Date,
    pub kind: String,
    pub title: String,
    pub specialty: Option<String>,
    pub doctor: Option<String>,
    pub clinic: Option<String>,
    pub summary: Option<String>,
    pub findings: Option<String>,
    pub recommendations: Option<String>,
    pub follow_up_date: Option<Date>,
    pub raw_payload_id: Option<i64>,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
    pub files_count: i64,
}

/// Input bundle for creating a new medical record with optional initial files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NewMedicalRecord {
    pub date: Date,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub specialty: Option<String>,
    #[serde(default)]
    pub doctor: Option<String>,
    #[serde(default)]
    pub clinic: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub findings: Option<String>,
    #[serde(default)]
    pub recommendations: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub follow_up_date: Option<Date>,
    #[serde(default)]
    pub raw_payload_id: Option<i64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub files: Vec<NewRecordFile>,
}

impl NewMedicalRecord {
    pub fn new(date: Date, kind: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            date,
            kind: kind.into(),
            title: title.into(),
            specialty: None,
            doctor: None,
            clinic: None,
            summary: None,
            findings: None,
            recommendations: None,
            body: None,
            follow_up_date: None,
            raw_payload_id: None,
            source: None,
            files: Vec::new(),
        }
    }
}

/// Partial update for an existing medical record.
/// Outer `None` leaves a field untouched; `Some(None)` clears a nullable field.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateMedicalRecord {
    pub date: Option<Date>,
    pub kind: Option<String>,
    pub title: Option<String>,
    pub specialty: Option<Option<String>>,
    pub doctor: Option<Option<String>>,
    pub clinic: Option<Option<String>>,
    pub summary: Option<Option<String>>,
    pub findings: Option<Option<String>>,
    pub recommendations: Option<Option<String>>,
    pub body: Option<Option<String>>,
    pub follow_up_date: Option<Option<Date>>,
}

/// Filter and pagination options for [`crate::records_service::list_records`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordListFilter {
    pub kind: Option<String>,
    pub specialty: Option<String>,
    pub query: Option<String>,
    pub start_date: Option<Date>,
    pub end_date: Option<Date>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Paginated list response with archive-wide specialty and kind facets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordListResult {
    pub items: Vec<MedicalRecordListItem>,
    pub total: i64,
    pub specialties: Vec<String>,
    pub kind_counts: BTreeMap<String, i64>,
}

pub fn medical_record_file_from_row(row: &DbRow) -> CoreResult<MedicalRecordFile> {
    Ok(MedicalRecordFile {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("medical_record_files.id missing".to_string()))?,
        record_id: row
            .opt_int("record_id")
            .ok_or_else(|| CoreError::Db("medical_record_files.record_id missing".to_string()))?,
        file_key: row
            .str("file_key")
            .ok_or_else(|| CoreError::Db("medical_record_files.file_key missing".to_string()))?,
        original_name: row.opt_str("original_name"),
        mime_type: row
            .str("mime_type")
            .ok_or_else(|| CoreError::Db("medical_record_files.mime_type missing".to_string()))?,
        size_bytes: row
            .opt_int("size_bytes")
            .ok_or_else(|| CoreError::Db("medical_record_files.size_bytes missing".to_string()))?,
        page_count: row.opt_int("page_count").unwrap_or(1),
        sort_order: row.opt_int("sort_order").unwrap_or(0),
        created_at: row.opt_datetime("created_at"),
    })
}
