//! Medical records domain service: CRUD, search/filtering, nearby lab linkage,
//! and attachment metadata management.

use std::collections::BTreeMap;

use jiff::civil::{Date, DateTime};
use jiff::ToSpan;

use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::{is_valid, Domain, Source, MEDICAL_RECORD_KINDS, SOURCES};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::raw_payload_service;
use vitals_core::timeutils::db_now;

use crate::records_types::{
    medical_record_file_from_row, DeletedRecordFile, MedicalRecordDetail, MedicalRecordFile,
    MedicalRecordListItem, NewMedicalRecord, NewRecordFile, RecordListFilter, RecordListResult,
    UpdateMedicalRecord, DEFAULT_RECORD_LIMIT, MAX_CLINIC_CHARS, MAX_DOCTOR_CHARS,
    MAX_FILE_KEY_CHARS, MAX_MIME_TYPE_CHARS, MAX_ORIGINAL_NAME_CHARS, MAX_RECORD_LIMIT,
    MAX_SPECIALTY_CHARS, MAX_TITLE_CHARS, NEARBY_LABS_WINDOW_DAYS,
};

struct StoredRecord {
    id: i64,
    date: Date,
    kind: String,
    title: String,
    specialty: Option<String>,
    doctor: Option<String>,
    clinic: Option<String>,
    summary: Option<String>,
    findings: Option<String>,
    recommendations: Option<String>,
    body: Option<String>,
    follow_up_date: Option<Date>,
    raw_payload_id: Option<i64>,
    domain: String,
    source: String,
    created_at: Option<DateTime>,
    updated_at: Option<DateTime>,
}

fn stored_record_from_row(row: &DbRow) -> CoreResult<StoredRecord> {
    Ok(StoredRecord {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("medical_records.id missing".to_string()))?,
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("medical_records.date missing".to_string()))?,
        kind: row
            .str("kind")
            .ok_or_else(|| CoreError::Db("medical_records.kind missing".to_string()))?,
        title: row
            .str("title")
            .ok_or_else(|| CoreError::Db("medical_records.title missing".to_string()))?,
        specialty: row.opt_str("specialty"),
        doctor: row.opt_str("doctor"),
        clinic: row.opt_str("clinic"),
        summary: row.opt_str("summary"),
        findings: row.opt_str("findings"),
        recommendations: row.opt_str("recommendations"),
        body: row.opt_str("body"),
        follow_up_date: row.opt_date("follow_up_date"),
        raw_payload_id: row.opt_int("raw_payload_id"),
        domain: row
            .str("domain")
            .unwrap_or_else(|| Domain::Medical.as_str().to_string()),
        source: row
            .str("source")
            .unwrap_or_else(|| Source::Manual.as_str().to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn list_item_from_row(row: &DbRow) -> CoreResult<MedicalRecordListItem> {
    Ok(MedicalRecordListItem {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("medical_records.id missing".to_string()))?,
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("medical_records.date missing".to_string()))?,
        kind: row
            .str("kind")
            .ok_or_else(|| CoreError::Db("medical_records.kind missing".to_string()))?,
        title: row
            .str("title")
            .ok_or_else(|| CoreError::Db("medical_records.title missing".to_string()))?,
        specialty: row.opt_str("specialty"),
        doctor: row.opt_str("doctor"),
        clinic: row.opt_str("clinic"),
        summary: row.opt_str("summary"),
        findings: row.opt_str("findings"),
        recommendations: row.opt_str("recommendations"),
        follow_up_date: row.opt_date("follow_up_date"),
        raw_payload_id: row.opt_int("raw_payload_id"),
        domain: row
            .str("domain")
            .unwrap_or_else(|| Domain::Medical.as_str().to_string()),
        source: row
            .str("source")
            .unwrap_or_else(|| Source::Manual.as_str().to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
        files_count: row.opt_int("files_count").unwrap_or(0),
    })
}

fn validate_kind(kind: &str) -> CoreResult<String> {
    let trimmed = kind.trim();
    if !is_valid(MEDICAL_RECORD_KINDS, trimmed) {
        return Err(CoreError::Validation(format!(
            "invalid medical record kind '{trimmed}'"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_title(title: &str) -> CoreResult<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Validation("title is required".to_string()));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(CoreError::Validation(format!(
            "title must be at most {MAX_TITLE_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_opt_text(
    value: Option<String>,
    field: &str,
    max_chars: Option<usize>,
) -> CoreResult<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Some(limit) = max_chars {
        if trimmed.chars().count() > limit {
            return Err(CoreError::Validation(format!(
                "{field} must be at most {limit} characters"
            )));
        }
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_source(source: Option<String>) -> CoreResult<String> {
    let Some(raw) = source else {
        return Ok(Source::Manual.as_str().to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Source::Manual.as_str().to_string());
    }
    if !is_valid(SOURCES, trimmed) {
        return Err(CoreError::Validation(format!("invalid source '{trimmed}'")));
    }
    Ok(trimmed.to_string())
}

struct ValidatedFile {
    file_key: String,
    original_name: Option<String>,
    mime_type: String,
    size_bytes: i64,
    page_count: i64,
    sort_order: Option<i64>,
}

fn validate_file(file: &NewRecordFile) -> CoreResult<ValidatedFile> {
    let file_key = file.file_key.trim();
    if file_key.is_empty() {
        return Err(CoreError::Validation("file_key is required".to_string()));
    }
    if file_key.chars().count() > MAX_FILE_KEY_CHARS {
        return Err(CoreError::Validation(format!(
            "file_key must be at most {MAX_FILE_KEY_CHARS} characters"
        )));
    }
    let mime_type = file.mime_type.trim();
    if mime_type.is_empty() {
        return Err(CoreError::Validation("mime_type is required".to_string()));
    }
    if mime_type.chars().count() > MAX_MIME_TYPE_CHARS {
        return Err(CoreError::Validation(format!(
            "mime_type must be at most {MAX_MIME_TYPE_CHARS} characters"
        )));
    }
    let original_name = normalize_opt_text(
        file.original_name.clone(),
        "original_name",
        Some(MAX_ORIGINAL_NAME_CHARS),
    )?;
    if file.size_bytes < 0 {
        return Err(CoreError::Validation(
            "size_bytes must be non-negative".to_string(),
        ));
    }
    if file.page_count < 1 {
        return Err(CoreError::Validation(
            "page_count must be at least 1".to_string(),
        ));
    }
    Ok(ValidatedFile {
        file_key: file_key.to_string(),
        original_name,
        mime_type: mime_type.to_string(),
        size_bytes: file.size_bytes,
        page_count: file.page_count,
        sort_order: file.sort_order,
    })
}

async fn load_record_files(conn: &mut Conn, record_id: i64) -> CoreResult<Vec<MedicalRecordFile>> {
    let rows = conn
        .query_all(
            "SELECT * FROM medical_record_files WHERE record_id = ? ORDER BY sort_order ASC, id ASC",
            vitals_core::params![record_id],
        )
        .await?;
    rows.iter().map(medical_record_file_from_row).collect()
}

async fn count_nearby_labs(conn: &mut Conn, on_date: Date) -> CoreResult<i64> {
    let start = on_date
        .checked_sub(NEARBY_LABS_WINDOW_DAYS.days())
        .unwrap_or(on_date);
    let end = on_date
        .checked_add(NEARBY_LABS_WINDOW_DAYS.days())
        .unwrap_or(on_date);
    let count = conn
        .query_scalar_i64(
            "SELECT COUNT(*) AS v FROM lab_results WHERE date >= ? AND date <= ?",
            vec![SqlVal::Date(start), SqlVal::Date(end)],
        )
        .await?
        .unwrap_or(0);
    Ok(count)
}

async fn insert_validated_files(
    conn: &mut Conn,
    record_id: i64,
    files: &[ValidatedFile],
    mut next_sort_order: i64,
    now: DateTime,
) -> CoreResult<Vec<MedicalRecordFile>> {
    let mut created = Vec::with_capacity(files.len());
    for file in files {
        let sort_order = match file.sort_order {
            Some(explicit) => explicit,
            None => {
                let assigned = next_sort_order;
                next_sort_order += 1;
                assigned
            }
        };
        let id = conn
            .insert(
                "INSERT INTO medical_record_files \
                 (record_id, file_key, original_name, mime_type, size_bytes, page_count, sort_order, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                vec![
                    SqlVal::Int(record_id),
                    file.file_key.clone().into(),
                    SqlVal::text_opt(file.original_name.clone()),
                    file.mime_type.clone().into(),
                    SqlVal::Int(file.size_bytes),
                    SqlVal::Int(file.page_count),
                    SqlVal::Int(sort_order),
                    SqlVal::DateTime(now),
                ],
            )
            .await?;
        let row = conn
            .query_one(
                "SELECT * FROM medical_record_files WHERE id = ?",
                vitals_core::params![id],
            )
            .await?
            .ok_or_else(|| CoreError::Internal("created medical record file not found".into()))?;
        created.push(medical_record_file_from_row(&row)?);
    }
    Ok(created)
}

/// Create a medical record with optional initial attachments. Marks
/// `raw_payload_id` as processed when present.
pub async fn create_record(
    conn: &mut Conn,
    input: NewMedicalRecord,
) -> CoreResult<MedicalRecordDetail> {
    let kind = validate_kind(&input.kind)?;
    let title = validate_title(&input.title)?;
    let specialty = normalize_opt_text(input.specialty, "specialty", Some(MAX_SPECIALTY_CHARS))?;
    let doctor = normalize_opt_text(input.doctor, "doctor", Some(MAX_DOCTOR_CHARS))?;
    let clinic = normalize_opt_text(input.clinic, "clinic", Some(MAX_CLINIC_CHARS))?;
    let summary = normalize_opt_text(input.summary, "summary", None)?;
    let findings = normalize_opt_text(input.findings, "findings", None)?;
    let recommendations = normalize_opt_text(input.recommendations, "recommendations", None)?;
    let body = normalize_opt_text(input.body, "body", None)?;
    let source = validate_source(input.source)?;

    let validated_files: Vec<ValidatedFile> = input
        .files
        .iter()
        .map(validate_file)
        .collect::<CoreResult<Vec<_>>>()?;

    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO medical_records \
             (date, kind, title, specialty, doctor, clinic, summary, findings, recommendations, \
              body, follow_up_date, raw_payload_id, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Date(input.date),
                kind.into(),
                title.into(),
                SqlVal::text_opt(specialty),
                SqlVal::text_opt(doctor),
                SqlVal::text_opt(clinic),
                SqlVal::text_opt(summary),
                SqlVal::text_opt(findings),
                SqlVal::text_opt(recommendations),
                SqlVal::text_opt(body),
                SqlVal::date_opt(input.follow_up_date),
                SqlVal::int_opt(input.raw_payload_id),
                Domain::Medical.as_str().into(),
                source.into(),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;

    if !validated_files.is_empty() {
        insert_validated_files(conn, id, &validated_files, 0, now).await?;
    }

    if let Some(raw_id) = input.raw_payload_id {
        let exists = conn
            .query_one(
                "SELECT id FROM raw_payloads WHERE id = ?",
                vitals_core::params![raw_id],
            )
            .await?;
        if exists.is_some() {
            raw_payload_service::mark_processed(conn, raw_id).await?;
        }
    }

    get_record(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("created medical record not found".to_string()))
}

/// Fetch one medical record with ordered files and nearby lab result count
/// (`date - 3 days ..= date + 3 days`).
pub async fn get_record(
    conn: &mut Conn,
    record_id: i64,
) -> CoreResult<Option<MedicalRecordDetail>> {
    let row = conn
        .query_one(
            "SELECT * FROM medical_records WHERE id = ?",
            vitals_core::params![record_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let rec = stored_record_from_row(&row)?;
    let files = load_record_files(conn, rec.id).await?;
    let nearby_labs_count = count_nearby_labs(conn, rec.date).await?;
    Ok(Some(MedicalRecordDetail {
        id: rec.id,
        date: rec.date,
        kind: rec.kind,
        title: rec.title,
        specialty: rec.specialty,
        doctor: rec.doctor,
        clinic: rec.clinic,
        summary: rec.summary,
        findings: rec.findings,
        recommendations: rec.recommendations,
        body: rec.body,
        follow_up_date: rec.follow_up_date,
        raw_payload_id: rec.raw_payload_id,
        domain: rec.domain,
        source: rec.source,
        created_at: rec.created_at,
        updated_at: rec.updated_at,
        files,
        nearby_labs_count,
    }))
}

fn row_matches_query(row: &DbRow, needle_lower: &str) -> bool {
    const SEARCH_COLUMNS: &[&str] = &[
        "title",
        "specialty",
        "doctor",
        "clinic",
        "summary",
        "findings",
        "recommendations",
        "body",
    ];
    SEARCH_COLUMNS.iter().any(|col| {
        row.opt_str(col)
            .map(|val| val.to_lowercase().contains(needle_lower))
            .unwrap_or(false)
    })
}

async fn load_facets(conn: &mut Conn) -> CoreResult<(Vec<String>, BTreeMap<String, i64>)> {
    let spec_rows = conn
        .query_all(
            "SELECT DISTINCT specialty FROM medical_records \
             WHERE specialty IS NOT NULL AND TRIM(specialty) != '' \
             ORDER BY specialty ASC",
            vec![],
        )
        .await?;
    let specialties: Vec<String> = spec_rows
        .iter()
        .filter_map(|r| r.opt_str("specialty"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let kind_rows = conn
        .query_all(
            "SELECT kind, COUNT(*) AS cnt FROM medical_records GROUP BY kind ORDER BY kind ASC",
            vec![],
        )
        .await?;
    let mut kind_counts = BTreeMap::new();
    for row in kind_rows {
        if let Some(kind) = row.opt_str("kind") {
            let cnt = row.opt_int("cnt").unwrap_or(0);
            kind_counts.insert(kind, cnt);
        }
    }
    Ok((specialties, kind_counts))
}

/// List medical records with optional kind, specialty, portable Unicode
/// case-insensitive substring query, and inclusive date range filters.
///
/// Items omit `body`, include `files_count`, and are sorted `date DESC, id DESC`.
/// `specialties` and `kind_counts` reflect the full archive so UI filter bars
/// keep their options and counts while filtered.
pub async fn list_records(
    conn: &mut Conn,
    filter: RecordListFilter,
) -> CoreResult<RecordListResult> {
    let limit = filter
        .limit
        .unwrap_or(DEFAULT_RECORD_LIMIT)
        .clamp(1, MAX_RECORD_LIMIT);
    let offset = filter.offset.unwrap_or(0).max(0);

    let kind_filter = filter
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let specialty_lower = filter
        .specialty
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let query_lower = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let mut wheres: Vec<String> = Vec::new();
    let mut base_params: Vec<SqlVal> = Vec::new();
    if let Some(kind) = kind_filter {
        wheres.push("m.kind = ?".to_string());
        base_params.push(kind.into());
    }
    if let Some(start) = filter.start_date {
        wheres.push("m.date >= ?".to_string());
        base_params.push(SqlVal::Date(start));
    }
    if let Some(end) = filter.end_date {
        wheres.push("m.date <= ?".to_string());
        base_params.push(SqlVal::Date(end));
    }
    let where_clause = if wheres.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", wheres.join(" AND "))
    };

    let (specialties, kind_counts) = load_facets(conn).await?;

    // Fast SQL-paginated path when no Unicode case-folding filter is active.
    if specialty_lower.is_none() && query_lower.is_none() {
        let count_sql = format!("SELECT COUNT(*) AS v FROM medical_records m{where_clause}");
        let total = conn
            .query_scalar_i64(&count_sql, base_params.clone())
            .await?
            .unwrap_or(0);

        let mut list_params = base_params;
        list_params.push(SqlVal::Int(limit));
        list_params.push(SqlVal::Int(offset));
        let list_sql = format!(
            "SELECT m.id, m.date, m.kind, m.title, m.specialty, m.doctor, m.clinic, \
                    m.summary, m.findings, m.recommendations, m.follow_up_date, \
                    m.raw_payload_id, m.domain, m.source, m.created_at, m.updated_at, \
                    COALESCE(f.cnt, 0) AS files_count \
             FROM medical_records m \
             LEFT JOIN ( \
                 SELECT record_id, COUNT(*) AS cnt \
                 FROM medical_record_files \
                 GROUP BY record_id \
             ) f ON f.record_id = m.id\
             {where_clause} \
             ORDER BY m.date DESC, m.id DESC \
             LIMIT ? OFFSET ?"
        );
        let rows = conn.query_all(&list_sql, list_params).await?;
        let items = rows
            .iter()
            .map(list_item_from_row)
            .collect::<CoreResult<Vec<_>>>()?;
        return Ok(RecordListResult {
            items,
            total,
            specialties,
            kind_counts,
        });
    }

    // Portable Unicode case-insensitive filtering in Rust (SQLite LOWER() is
    // ASCII-only and would miss Cyrillic or accented text).
    let body_col = if query_lower.is_some() {
        ", m.body"
    } else {
        ""
    };
    let fetch_sql = format!(
        "SELECT m.id, m.date, m.kind, m.title, m.specialty, m.doctor, m.clinic, \
                m.summary, m.findings, m.recommendations, m.follow_up_date, \
                m.raw_payload_id, m.domain, m.source, m.created_at, m.updated_at, \
                COALESCE(f.cnt, 0) AS files_count{body_col} \
         FROM medical_records m \
         LEFT JOIN ( \
             SELECT record_id, COUNT(*) AS cnt \
             FROM medical_record_files \
             GROUP BY record_id \
         ) f ON f.record_id = m.id\
         {where_clause} \
         ORDER BY m.date DESC, m.id DESC"
    );
    let rows = conn.query_all(&fetch_sql, base_params).await?;
    let matched: Vec<&DbRow> = rows
        .iter()
        .filter(|row| {
            if let Some(ref spec_needle) = specialty_lower {
                let matches_spec = row
                    .opt_str("specialty")
                    .map(|s| s.trim().to_lowercase() == *spec_needle)
                    .unwrap_or(false);
                if !matches_spec {
                    return false;
                }
            }
            if let Some(ref q_needle) = query_lower {
                if !row_matches_query(row, q_needle) {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = matched.len() as i64;
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let take = usize::try_from(limit).unwrap_or(MAX_RECORD_LIMIT as usize);
    let items = matched
        .into_iter()
        .skip(start)
        .take(take)
        .map(list_item_from_row)
        .collect::<CoreResult<Vec<_>>>()?;

    Ok(RecordListResult {
        items,
        total,
        specialties,
        kind_counts,
    })
}

/// Partial update of a medical record; `Some(None)` explicitly clears a
/// nullable column while `None` leaves it unchanged.
pub async fn update_record(
    conn: &mut Conn,
    record_id: i64,
    patch: UpdateMedicalRecord,
) -> CoreResult<Option<MedicalRecordDetail>> {
    let row = conn
        .query_one(
            "SELECT * FROM medical_records WHERE id = ?",
            vitals_core::params![record_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut rec = stored_record_from_row(&row)?;

    if let Some(date) = patch.date {
        rec.date = date;
    }
    if let Some(kind) = patch.kind {
        rec.kind = validate_kind(&kind)?;
    }
    if let Some(title) = patch.title {
        rec.title = validate_title(&title)?;
    }
    if let Some(specialty) = patch.specialty {
        rec.specialty = normalize_opt_text(specialty, "specialty", Some(MAX_SPECIALTY_CHARS))?;
    }
    if let Some(doctor) = patch.doctor {
        rec.doctor = normalize_opt_text(doctor, "doctor", Some(MAX_DOCTOR_CHARS))?;
    }
    if let Some(clinic) = patch.clinic {
        rec.clinic = normalize_opt_text(clinic, "clinic", Some(MAX_CLINIC_CHARS))?;
    }
    if let Some(summary) = patch.summary {
        rec.summary = normalize_opt_text(summary, "summary", None)?;
    }
    if let Some(findings) = patch.findings {
        rec.findings = normalize_opt_text(findings, "findings", None)?;
    }
    if let Some(recommendations) = patch.recommendations {
        rec.recommendations = normalize_opt_text(recommendations, "recommendations", None)?;
    }
    if let Some(body) = patch.body {
        rec.body = normalize_opt_text(body, "body", None)?;
    }
    if let Some(follow_up_date) = patch.follow_up_date {
        rec.follow_up_date = follow_up_date;
    }

    let now = db_now();
    conn.execute(
        "UPDATE medical_records \
         SET date = ?, kind = ?, title = ?, specialty = ?, doctor = ?, clinic = ?, \
             summary = ?, findings = ?, recommendations = ?, body = ?, \
             follow_up_date = ?, updated_at = ? \
         WHERE id = ?",
        vec![
            SqlVal::Date(rec.date),
            rec.kind.into(),
            rec.title.into(),
            SqlVal::text_opt(rec.specialty),
            SqlVal::text_opt(rec.doctor),
            SqlVal::text_opt(rec.clinic),
            SqlVal::text_opt(rec.summary),
            SqlVal::text_opt(rec.findings),
            SqlVal::text_opt(rec.recommendations),
            SqlVal::text_opt(rec.body),
            SqlVal::date_opt(rec.follow_up_date),
            SqlVal::DateTime(now),
            SqlVal::Int(record_id),
        ],
    )
    .await?;

    get_record(conn, record_id).await
}

/// Delete a medical record and return its attached `(file_key, page_count)`
/// entries so the caller can remove files on disk after committing.
/// Returns `Ok(None)` when the record does not exist.
pub async fn delete_record(
    conn: &mut Conn,
    record_id: i64,
) -> CoreResult<Option<Vec<DeletedRecordFile>>> {
    let exists = conn
        .query_one(
            "SELECT id FROM medical_records WHERE id = ?",
            vitals_core::params![record_id],
        )
        .await?;
    if exists.is_none() {
        return Ok(None);
    }

    let file_rows = conn
        .query_all(
            "SELECT file_key, page_count FROM medical_record_files \
             WHERE record_id = ? ORDER BY sort_order ASC, id ASC",
            vitals_core::params![record_id],
        )
        .await?;
    let mut files = Vec::with_capacity(file_rows.len());
    for row in file_rows {
        let file_key = row
            .str("file_key")
            .ok_or_else(|| CoreError::Db("medical_record_files.file_key missing".to_string()))?;
        let page_count = row.opt_int("page_count").unwrap_or(1);
        files.push(DeletedRecordFile {
            file_key,
            page_count,
        });
    }

    let affected = conn
        .execute(
            "DELETE FROM medical_records WHERE id = ?",
            vitals_core::params![record_id],
        )
        .await?;
    if affected == 0 {
        return Ok(None);
    }
    Ok(Some(files))
}

/// Append one or more file metadata rows to an existing medical record.
pub async fn add_record_files(
    conn: &mut Conn,
    record_id: i64,
    files: &[NewRecordFile],
) -> CoreResult<Vec<MedicalRecordFile>> {
    let exists = conn
        .query_one(
            "SELECT id FROM medical_records WHERE id = ?",
            vitals_core::params![record_id],
        )
        .await?;
    if exists.is_none() {
        return Err(CoreError::NotFound(format!("medical_record {record_id}")));
    }

    let validated: Vec<ValidatedFile> = files
        .iter()
        .map(validate_file)
        .collect::<CoreResult<Vec<_>>>()?;
    if validated.is_empty() {
        return Ok(Vec::new());
    }

    let max_order = conn
        .query_scalar_i64(
            "SELECT COALESCE(MAX(sort_order), -1) AS v FROM medical_record_files WHERE record_id = ?",
            vitals_core::params![record_id],
        )
        .await?
        .unwrap_or(-1);
    let now = db_now();
    let created = insert_validated_files(conn, record_id, &validated, max_order + 1, now).await?;
    conn.execute(
        "UPDATE medical_records SET updated_at = ? WHERE id = ?",
        vec![SqlVal::DateTime(now), SqlVal::Int(record_id)],
    )
    .await?;
    Ok(created)
}

/// Fetch one attached file row scoped to `record_id`.
pub async fn get_record_file(
    conn: &mut Conn,
    record_id: i64,
    file_id: i64,
) -> CoreResult<Option<MedicalRecordFile>> {
    let row = conn
        .query_one(
            "SELECT * FROM medical_record_files WHERE id = ? AND record_id = ?",
            vitals_core::params![file_id, record_id],
        )
        .await?;
    row.as_ref().map(medical_record_file_from_row).transpose()
}

/// Delete one attached file row scoped to `record_id`, returning its
/// `(file_key, page_count)` for post-commit disk cleanup.
pub async fn delete_record_file(
    conn: &mut Conn,
    record_id: i64,
    file_id: i64,
) -> CoreResult<Option<DeletedRecordFile>> {
    let row = conn
        .query_one(
            "SELECT file_key, page_count FROM medical_record_files WHERE id = ? AND record_id = ?",
            vitals_core::params![file_id, record_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let file_key = row
        .str("file_key")
        .ok_or_else(|| CoreError::Db("medical_record_files.file_key missing".to_string()))?;
    let page_count = row.opt_int("page_count").unwrap_or(1);

    let affected = conn
        .execute(
            "DELETE FROM medical_record_files WHERE id = ? AND record_id = ?",
            vitals_core::params![file_id, record_id],
        )
        .await?;
    if affected == 0 {
        return Ok(None);
    }

    let now = db_now();
    conn.execute(
        "UPDATE medical_records SET updated_at = ? WHERE id = ?",
        vec![SqlVal::DateTime(now), SqlVal::Int(record_id)],
    )
    .await?;
    Ok(Some(DeletedRecordFile {
        file_key,
        page_count,
    }))
}
