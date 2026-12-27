//! MCP tool handlers for medical records: doctors' reports, imaging,
//! prescriptions, discharge summaries and other documents.

use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;
use vitals_core::db::Conn;
use vitals_core::enums::{Source, MEDICAL_RECORD_KINDS};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::format_date;
use vitals_labs::{
    MedicalRecordDetail, MedicalRecordFile, MedicalRecordListItem, NewMedicalRecord,
    RecordListFilter, UpdateMedicalRecord,
};
use vitals_media::photo_derivatives;
use vitals_runtime::AppState;

use super::common::{
    build_given, check_route, choice_error, error_value, opt_i64, opt_str, opt_str_list,
    parse_date, parse_limit,
};
use super::photos::scaled_jpeg;
use super::{core_error_outcome, ToolOutcome};

const RECORDS_PER_LIST_MAX: i64 = 200;
const CLEARABLE: &[&str] = &[
    "specialty",
    "doctor",
    "clinic",
    "summary",
    "findings",
    "recommendations",
    "body",
    "follow_up_date",
];

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    let result = match name {
        "get_medical_records" => get_medical_records(args, state).await,
        "save_medical_record" => save_medical_record(args, state).await,
        _ => return None,
    };
    Some(result.unwrap_or_else(|outcome| outcome))
}

fn put(out: &mut Map<String, Value>, key: &str, value: &Option<String>) {
    if let Some(text) = value {
        out.insert(key.to_string(), json!(text));
    }
}

fn list_item_json(item: &MedicalRecordListItem) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(item.id));
    out.insert("date".into(), json!(format_date(item.date)));
    out.insert("kind".into(), json!(item.kind));
    out.insert("title".into(), json!(item.title));
    put(&mut out, "specialty", &item.specialty);
    put(&mut out, "doctor", &item.doctor);
    put(&mut out, "clinic", &item.clinic);
    put(&mut out, "summary", &item.summary);
    if let Some(day) = item.follow_up_date {
        out.insert("follow_up_date".into(), json!(format_date(day)));
    }
    out.insert("files_count".into(), json!(item.files_count));
    Value::Object(out)
}

fn is_pdf(file: &MedicalRecordFile) -> bool {
    file.mime_type.eq_ignore_ascii_case("application/pdf")
}

fn pages_of(file: &MedicalRecordFile) -> i64 {
    if is_pdf(file) {
        file.page_count.max(1)
    } else {
        1
    }
}

fn detail_json(detail: &MedicalRecordDetail) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("id".into(), json!(detail.id));
    out.insert("date".into(), json!(format_date(detail.date)));
    out.insert("kind".into(), json!(detail.kind));
    out.insert("title".into(), json!(detail.title));
    put(&mut out, "specialty", &detail.specialty);
    put(&mut out, "doctor", &detail.doctor);
    put(&mut out, "clinic", &detail.clinic);
    put(&mut out, "summary", &detail.summary);
    put(&mut out, "findings", &detail.findings);
    put(&mut out, "recommendations", &detail.recommendations);
    put(&mut out, "body", &detail.body);
    if let Some(day) = detail.follow_up_date {
        out.insert("follow_up_date".into(), json!(format_date(day)));
    }
    out.insert("source".into(), json!(detail.source));
    out.insert("nearby_labs_count".into(), json!(detail.nearby_labs_count));
    let files: Vec<Value> = detail
        .files
        .iter()
        .map(|file| {
            json!({
                "id": file.id,
                "name": file.original_name,
                "mime_type": file.mime_type,
                "pages": pages_of(file),
                "url": photo_derivatives::download_url_for_file(&file.file_key),
            })
        })
        .collect();
    out.insert("files".into(), Value::Array(files));
    out
}

/// The preview copy behind page `page`, counted from 1 across all the files.
/// Files other than PDFs fall back to the original when no copy exists yet.
fn page_path(files: &[MedicalRecordFile], page: i64) -> Option<PathBuf> {
    let uploads = vitals_media::static_dir_from_env().join("uploads");
    let mut left = page;
    for file in files {
        let pages = pages_of(file);
        if left > pages {
            left -= pages;
            continue;
        }
        let keys = if is_pdf(file) {
            let page = usize::try_from(left).ok()?;
            vec![photo_derivatives::page_derived_key(
                &file.file_key,
                page,
                photo_derivatives::SCREEN,
            )]
        } else {
            vec![
                photo_derivatives::derived_key(&file.file_key, photo_derivatives::SCREEN),
                file.file_key.clone(),
            ]
        };
        return keys
            .iter()
            .filter_map(|key| vitals_media::resolve_upload_path(&uploads, key).ok())
            .find(|path| path.is_file());
    }
    None
}

async fn record_outcome(
    detail: &MedicalRecordDetail,
    page: Option<i64>,
    max_px: i64,
) -> ToolOutcome {
    let mut out = detail_json(detail);
    let Some(page) = page else {
        return ToolOutcome::Value(Value::Object(out));
    };
    let total: i64 = detail.files.iter().map(pages_of).sum();
    if !(1..=total).contains(&page) {
        return error_value(if total == 0 {
            format!("medical record {} has no attached files", detail.id)
        } else {
            format!("page must be between 1 and {total}")
        });
    }
    let rendered = match page_path(&detail.files, page) {
        Some(path) => {
            let px = max_px.clamp(256, 2048) as u32;
            match tokio::task::spawn_blocking(move || scaled_jpeg(&path, px)).await {
                Ok(result) => result,
                Err(err) => Err(err.to_string()),
            }
        }
        None => Err("no preview on disk".to_string()),
    };
    out.insert("page".into(), json!(page));
    out.insert("pages_total".into(), json!(total));
    let data = match rendered {
        Ok(data) => data,
        Err(err) => {
            tracing::warn!(
                "mcp: cannot render medical record {} page {page}: {err}",
                detail.id
            );
            out.insert("error".into(), json!("this page can't be rendered here"));
            return ToolOutcome::Value(Value::Object(out));
        }
    };
    ToolOutcome::Blocks(vec![
        json!({"type": "text", "text": Value::Object(out).to_string()}),
        json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&data),
            "mimeType": "image/jpeg",
        }),
    ])
}

async fn get_medical_records(
    args: &Value,
    state: &Arc<AppState>,
) -> Result<ToolOutcome, ToolOutcome> {
    let given = build_given(
        args,
        &[
            "record_id",
            "page",
            "max_px",
            "kind",
            "specialty",
            "query",
            "start_date",
            "end_date",
            "limit",
        ],
    );
    if let Some(record_id) = opt_i64(args, "record_id")? {
        check_route(
            "get_medical_records(record_id)",
            &given,
            &["record_id", "page", "max_px"],
            &["record_id"],
        )?;
        let page = opt_i64(args, "page")?;
        let max_px = opt_i64(args, "max_px")?.unwrap_or(1600);
        let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
        let detail = vitals_labs::get_record(&mut conn, record_id)
            .await
            .map_err(core_error_outcome)?
            .ok_or_else(|| error_value(format!("medical record {record_id} not found")))?;
        drop(conn);
        return Ok(record_outcome(&detail, page, max_px).await);
    }

    check_route(
        "get_medical_records",
        &given,
        &[
            "kind",
            "specialty",
            "query",
            "start_date",
            "end_date",
            "limit",
        ],
        &[],
    )?;
    let kind = opt_str(args, "kind")?;
    if let Some(kind) = &kind {
        if !MEDICAL_RECORD_KINDS.contains(&kind.as_str()) {
            return Err(ToolOutcome::Value(choice_error(
                "kind",
                &json!(kind),
                MEDICAL_RECORD_KINDS,
            )));
        }
    }
    let filter = RecordListFilter {
        kind,
        specialty: opt_str(args, "specialty")?,
        query: opt_str(args, "query")?,
        start_date: parse_date(args.get("start_date"), None, "start_date")?,
        end_date: parse_date(args.get("end_date"), None, "end_date")?,
        limit: Some(parse_limit(args.get("limit"), 50, RECORDS_PER_LIST_MAX)?),
        offset: None,
    };
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    let found = vitals_labs::list_records(&mut conn, filter)
        .await
        .map_err(core_error_outcome)?;
    Ok(ToolOutcome::Value(json!({
        "records": found.items.iter().map(list_item_json).collect::<Vec<_>>(),
        "total": found.total,
        "specialties": found.specialties,
    })))
}

struct Change {
    record_id: Option<i64>,
    patch: UpdateMedicalRecord,
}

fn read_change(args: &Value) -> Result<Change, ToolOutcome> {
    let clear = opt_str_list(args, "clear")?.unwrap_or_default();
    if let Some(unknown) = clear.iter().find(|f| !CLEARABLE.contains(&f.as_str())) {
        return Err(error_value(format!(
            "cannot clear '{unknown}', only: {}",
            CLEARABLE.join(", ")
        )));
    }
    let cleared = |key: &str| clear.iter().any(|f| f == key);
    // A new value wins over clearing the same field.
    let text = |key: &str| -> Result<Option<Option<String>>, ToolOutcome> {
        Ok(match opt_str(args, key)? {
            Some(value) => Some(Some(value)),
            None => cleared(key).then_some(None),
        })
    };
    let follow_up_date = match parse_date(args.get("follow_up_date"), None, "follow_up_date")? {
        Some(day) => Some(Some(day)),
        None => cleared("follow_up_date").then_some(None),
    };
    Ok(Change {
        record_id: opt_i64(args, "record_id")?,
        patch: UpdateMedicalRecord {
            date: parse_date(args.get("on_date"), None, "on_date")?,
            kind: opt_str(args, "kind")?,
            title: opt_str(args, "title")?,
            specialty: text("specialty")?,
            doctor: text("doctor")?,
            clinic: text("clinic")?,
            summary: text("summary")?,
            findings: text("findings")?,
            recommendations: text("recommendations")?,
            body: text("body")?,
            follow_up_date,
        },
    })
}

async fn apply(conn: &mut Conn, change: Change) -> CoreResult<MedicalRecordDetail> {
    let patch = change.patch;
    if let Some(id) = change.record_id {
        return vitals_labs::update_record(conn, id, patch)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("medical record {id} not found")));
    }
    let (Some(date), Some(title)) = (patch.date, patch.title) else {
        return Err(CoreError::Validation(
            "a new medical record needs: title, on_date".to_string(),
        ));
    };
    let mut input = NewMedicalRecord::new(
        date,
        patch.kind.unwrap_or_else(|| "consultation".to_string()),
        title,
    );
    input.specialty = patch.specialty.flatten();
    input.doctor = patch.doctor.flatten();
    input.clinic = patch.clinic.flatten();
    input.summary = patch.summary.flatten();
    input.findings = patch.findings.flatten();
    input.recommendations = patch.recommendations.flatten();
    input.body = patch.body.flatten();
    input.follow_up_date = patch.follow_up_date.flatten();
    input.source = Some(Source::Mcp.as_str().to_string());
    vitals_labs::create_record(conn, input).await
}

async fn save_medical_record(
    args: &Value,
    state: &Arc<AppState>,
) -> Result<ToolOutcome, ToolOutcome> {
    let change = read_change(args)?;
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    conn.begin().await.map_err(core_error_outcome)?;
    let saved = match apply(&mut conn, change).await {
        Ok(saved) => saved,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(core_error_outcome(err));
        }
    };
    conn.commit().await.map_err(core_error_outcome)?;
    Ok(ToolOutcome::Value(Value::Object(detail_json(&saved))))
}

/// Delete a record together with its scans; `false` when nothing has that id.
pub(crate) async fn delete_medical_record(
    state: &Arc<AppState>,
    record_id: i64,
) -> CoreResult<bool> {
    let mut conn = state.db.acquire().await?;
    conn.begin().await?;
    let files = match vitals_labs::delete_record(&mut conn, record_id).await {
        Ok(files) => files,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(err);
        }
    };
    conn.commit().await?;
    let Some(files) = files else {
        return Ok(false);
    };
    let uploads = vitals_media::static_dir_from_env().join("uploads");
    for file in files {
        let pages = usize::try_from(file.page_count.max(0)).unwrap_or(0);
        if let Err(err) =
            vitals_media::delete_file_and_derivatives_async(&uploads, &file.file_key, pages).await
        {
            tracing::warn!("could not delete record file {}: {err}", file.file_key);
        }
    }
    Ok(true)
}
