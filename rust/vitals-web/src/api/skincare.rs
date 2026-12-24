//! `/api/v1/skincare` routes (ported from `web/api/skincare.py`).

use super::photo_upload::{self, StagedPhoto};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;
use vitals_care::skincare_service::{
    self, ProductInput, SkincareLog, SkincareLogInput, SkincarePhoto, SkincareProduct,
};
use vitals_runtime::AppState;

use crate::api_errors::{ensure_module, http_error, invalid, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{camelize_keys, empty, json as json_response, json_ok, parse_json_object};
use crate::static_files::{
    classify_multipart_error, content_length_exceeds, drain_field, read_field_capped, static_dir,
    BodyReadError,
};

const MAX_PHOTOS_PER_UPLOAD: usize = 5;
const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
const MAX_UPLOAD_REQUEST_BYTES: usize = MAX_PHOTOS_PER_UPLOAD * MAX_UPLOAD_BYTES + 1024 * 1024;
const IMAGE_EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp", ".heic", ".heif"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/skincare", get(read_skincare))
        .route("/skincare/logs", post(upsert_log))
        .route("/skincare/logs/{log_id}", delete(delete_log))
        .route("/skincare/observations", post(create_observation))
        .route(
            "/skincare/observations/{obs_id}",
            delete(delete_observation),
        )
        .route("/skincare/products", post(create_product))
        .route(
            "/skincare/products/{product_id}",
            patch(update_product).delete(delete_product),
        )
        .route("/skincare/checks", post(set_check))
        .route("/skincare/notes", put(set_note))
        .route(
            "/skincare/photos",
            post(upload_photos).layer(DefaultBodyLimit::max(MAX_UPLOAD_REQUEST_BYTES)),
        )
        .route("/skincare/photos/{photo_id}", delete(delete_photo))
}

// ── Request validation helpers ───────────────────────────────────────────────

fn parse_body(bytes: &[u8]) -> ApiResult<Map<String, Value>> {
    parse_json_object(bytes).map_err(ApiError::from_response)
}

fn field_422(field: &str, msg: &str) -> ApiError {
    let body = json!({
        "detail": [{
            "type": "value_error",
            "loc": ["body", field],
            "msg": msg,
        }]
    });
    ApiError::from_response(json_response(StatusCode::UNPROCESSABLE_ENTITY, &body))
}

fn required_string(map: &Map<String, Value>, field: &str) -> ApiResult<String> {
    match map.get(field) {
        None | Some(Value::Null) => Err(field_422(field, "Field required")),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(field_422(field, "Input should be a valid string")),
    }
}

fn optional_string(map: &Map<String, Value>, field: &str) -> ApiResult<Option<String>> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(field_422(field, "Input should be a valid string")),
    }
}

fn string_or_default(map: &Map<String, Value>, field: &str, default: &str) -> ApiResult<String> {
    match map.get(field) {
        None => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(field_422(field, "Input should be a valid string")),
    }
}

fn bool_or_default(map: &Map<String, Value>, field: &str, default: bool) -> ApiResult<bool> {
    match map.get(field) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(field_422(field, "Input should be a valid boolean")),
    }
}

fn optional_bool(map: &Map<String, Value>, field: &str) -> ApiResult<Option<bool>> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(field_422(field, "Input should be a valid boolean")),
    }
}

fn optional_i64(map: &Map<String, Value>, field: &str) -> ApiResult<Option<i64>> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| field_422(field, "Input should be a valid integer")),
        Some(_) => Err(field_422(field, "Input should be a valid integer")),
    }
}

fn parse_i64_list(value: &Value, field: &str) -> ApiResult<Vec<i64>> {
    let Value::Array(items) = value else {
        return Err(field_422(field, "Input should be a valid list"));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let n = item
            .as_i64()
            .ok_or_else(|| field_422(field, "Input should be a valid integer"))?;
        out.push(n);
    }
    Ok(out)
}

fn schedule_days_create(map: &Map<String, Value>) -> ApiResult<Vec<i64>> {
    match map.get("schedule_days") {
        None => Ok(Vec::new()),
        Some(value) => parse_i64_list(value, "schedule_days"),
    }
}

fn schedule_days_update(map: &Map<String, Value>) -> ApiResult<Option<Vec<i64>>> {
    match map.get("schedule_days") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_i64_list(value, "schedule_days").map(Some),
    }
}

fn validate_step(step: Option<i64>) -> ApiResult<Option<i64>> {
    if let Some(value) = step {
        if value < 1 {
            return Err(field_422(
                "step",
                "Input should be greater than or equal to 1",
            ));
        }
        if value > 99 {
            return Err(field_422(
                "step",
                "Input should be less than or equal to 99",
            ));
        }
    }
    Ok(step)
}

fn parse_date_field(value: &str) -> ApiResult<Date> {
    Date::strptime("%Y-%m-%d", value)
        .map_err(|_| invalid(format!("Invalid isoformat string: '{value}'")))
}

// ── Response shaping ─────────────────────────────────────────────────────────

fn log_item_json(row: &SkincareLog) -> Value {
    json!({
        "id": row.id,
        "date": row.date.strftime("%Y-%m-%d").to_string(),
        "retinoid": row.retinoid,
        "azelaic": row.azelaic,
        "peel": row.peel,
        "niacinamideSpf": row.niacinamide_spf,
        "moisturizer": row.moisturizer,
        "vitaminC": row.vitamin_c,
        "benzoylPeroxide": row.benzoyl_peroxide,
        "note": row.note,
    })
}

fn product_item_json(row: &SkincareProduct) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "type": row.r#type,
        "activeIngredient": row.active_ingredient,
        "ing": row.active_ingredient,
        "description": row.description,
        "desc": row.description,
        "usageInstructions": row.usage_instructions,
        "use": row.usage_instructions,
        "usageMorning": row.usage_morning,
        "usageEvening": row.usage_evening,
        "step": row.step,
        "defaultTime": row.default_time,
        "time": row.default_time,
        "scheduleDays": row.schedule_days,
        "days": row.schedule_days,
        "active": row.active,
        "on": row.active,
        "activeFlag": row.active_flag,
    })
}

fn photo_item_json(row: &SkincarePhoto) -> Value {
    let urls = vitals_media::photo_derivatives::photo_urls(&row.file_key);
    json!({
        "id": row.id,
        "date": row.date.strftime("%Y-%m-%d").to_string(),
        "url": urls.get("url").cloned().unwrap_or_default(),
        "thumbUrl": urls.get("thumb_url").cloned().unwrap_or_default(),
        "screenUrl": urls.get("screen_url").cloned().unwrap_or_default(),
        "note": row.note,
    })
}

fn strip_plan_item_types(day: &mut Map<String, Value>) {
    for slot in ["morning", "evening"] {
        if let Some(Value::Array(items)) = day.get_mut(slot) {
            for item in items.iter_mut() {
                if let Value::Object(obj) = item {
                    obj.remove("type");
                }
            }
        }
    }
}

fn plan_json(plan: Value) -> Value {
    let mut camel = camelize_keys(&plan);
    if let Value::Object(map) = &mut camel {
        strip_plan_item_types(map);
    }
    camel
}

fn collect_json(data: Value) -> Value {
    let mut camel = camelize_keys(&data);
    if let Value::Object(map) = &mut camel {
        if let Some(Value::Object(plan)) = map.get_mut("plan") {
            strip_plan_item_types(plan);
        }
        if let Some(Value::Array(days)) = map.get_mut("history") {
            for day in days.iter_mut() {
                if let Value::Object(obj) = day {
                    strip_plan_item_types(obj);
                }
            }
        }
    }
    camel
}

// ── Read dashboard ───────────────────────────────────────────────────────────

async fn read_skincare(State(state): State<Arc<AppState>>, _auth: Authed) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let data = skincare_service::collect(&mut conn)
        .await
        .map_err(ApiError::from)?;
    Ok(json_ok(&collect_json(data)))
}

// ── Logs ─────────────────────────────────────────────────────────────────────

async fn upsert_log(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let map = parse_body(&body)?;

    let date_str = required_string(&map, "date")?;
    let on_date = parse_date_field(&date_str)?;
    let input = SkincareLogInput {
        retinoid: bool_or_default(&map, "retinoid", false)?,
        azelaic: bool_or_default(&map, "azelaic", false)?,
        peel: bool_or_default(&map, "peel", false)?,
        niacinamide_spf: bool_or_default(&map, "niacinamide_spf", false)?,
        moisturizer: bool_or_default(&map, "moisturizer", false)?,
        vitamin_c: bool_or_default(&map, "vitamin_c", false)?,
        benzoyl_peroxide: bool_or_default(&map, "benzoyl_peroxide", false)?,
        note: optional_string(&map, "note")?,
        override_conflict: bool_or_default(&map, "override", false)?,
    };

    conn.begin().await.map_err(ApiError::from)?;
    let row = match skincare_service::upsert_log(&mut conn, on_date, &input).await {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    let body = log_item_json(&row);
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&body))
}

async fn delete_log(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(log_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match skincare_service::delete_log(&mut conn, log_id).await {
        Ok(deleted) => deleted,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(empty(StatusCode::NO_CONTENT))
}

// ── Observations ─────────────────────────────────────────────────────────────

async fn create_observation(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let map = parse_body(&body)?;

    let date_str = required_string(&map, "date")?;
    let on_date = parse_date_field(&date_str)?;
    let inflammation = optional_i64(&map, "inflammation")?;
    let pih = optional_i64(&map, "pih")?;
    let zone = optional_string(&map, "zone")?;
    let note = optional_string(&map, "note")?;

    conn.begin().await.map_err(ApiError::from)?;
    let row = match skincare_service::add_observation(
        &mut conn,
        on_date,
        inflammation,
        pih,
        zone.as_deref(),
        note.as_deref(),
    )
    .await
    {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_response(StatusCode::CREATED, &json!({ "id": row.id })))
}

async fn delete_observation(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(obs_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match skincare_service::delete_observation(&mut conn, obs_id).await {
        Ok(deleted) => deleted,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(empty(StatusCode::NO_CONTENT))
}

// ── Products ─────────────────────────────────────────────────────────────────

async fn create_product(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let map = parse_body(&body)?;

    let raw_name = required_string(&map, "name")?;
    let raw_type = required_string(&map, "type")?;
    let name = raw_name.trim().to_string();
    let type_val = raw_type.trim().to_string();
    if name.is_empty() {
        return Err(invalid("name is required"));
    }
    if type_val.is_empty() {
        return Err(invalid("type is required"));
    }
    let step = validate_step(optional_i64(&map, "step")?)?;
    let input = ProductInput {
        name,
        r#type: type_val,
        active_ingredient: optional_string(&map, "active_ingredient")?,
        description: optional_string(&map, "description")?,
        usage_instructions: optional_string(&map, "usage_instructions")?,
        default_time: string_or_default(&map, "default_time", "evening")?,
        schedule_days: schedule_days_create(&map)?,
        active: bool_or_default(&map, "active", true)?,
        active_flag: optional_string(&map, "active_flag")?,
        usage_morning: optional_string(&map, "usage_morning")?,
        usage_evening: optional_string(&map, "usage_evening")?,
        step,
    };

    conn.begin().await.map_err(ApiError::from)?;
    let row = match skincare_service::add_product(&mut conn, &input).await {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_response(StatusCode::CREATED, &json!({ "id": row.id })))
}

async fn update_product(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(product_id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let map = parse_body(&body)?;

    let Some(existing) = skincare_service::get_product(&mut conn, product_id)
        .await
        .map_err(ApiError::from)?
    else {
        return Err(not_found());
    };

    let name = match optional_string(&map, "name")? {
        Some(value) => {
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                return Err(invalid("name cannot be empty"));
            }
            trimmed
        }
        None => existing.name.clone(),
    };
    let type_val = match optional_string(&map, "type")? {
        Some(value) => {
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                return Err(invalid("type cannot be empty"));
            }
            trimmed
        }
        None => existing.r#type.clone(),
    };

    let active_flag = if map.contains_key("active_flag") {
        optional_string(&map, "active_flag")?
    } else {
        existing.active_flag.clone()
    };
    let usage_morning = if map.contains_key("usage_morning") {
        optional_string(&map, "usage_morning")?
    } else {
        existing.usage_morning.clone()
    };
    let usage_evening = if map.contains_key("usage_evening") {
        optional_string(&map, "usage_evening")?
    } else {
        existing.usage_evening.clone()
    };
    let step = if map.contains_key("step") {
        validate_step(optional_i64(&map, "step")?)?
    } else {
        existing.step
    };
    let schedule_days =
        schedule_days_update(&map)?.unwrap_or_else(|| existing.schedule_days.clone());
    let active = optional_bool(&map, "active")?.unwrap_or(existing.active);

    let input = ProductInput {
        name,
        r#type: type_val,
        active_ingredient: super::common::double_opt_str(&map, "active_ingredient")?
            .unwrap_or_else(|| existing.active_ingredient.clone()),
        description: super::common::double_opt_str(&map, "description")?
            .unwrap_or_else(|| existing.description.clone()),
        usage_instructions: super::common::double_opt_str(&map, "usage_instructions")?
            .unwrap_or_else(|| existing.usage_instructions.clone()),
        default_time: optional_string(&map, "default_time")?
            .unwrap_or(existing.default_time.clone()),
        schedule_days,
        active,
        active_flag,
        usage_morning,
        usage_evening,
        step,
    };

    conn.begin().await.map_err(ApiError::from)?;
    let row = match skincare_service::update_product(&mut conn, product_id, &input).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return Err(not_found());
        }
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    let body = product_item_json(&row);
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&body))
}

async fn delete_product(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(product_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match skincare_service::delete_product(&mut conn, product_id).await {
        Ok(deleted) => deleted,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(empty(StatusCode::NO_CONTENT))
}

// ── The day's ticks and notes ────────────────────────────────────────────────

async fn set_check(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let map = parse_body(&body)?;

    let date_str = required_string(&map, "date")?;
    let on_date = parse_date_field(&date_str)?;
    let slot = required_string(&map, "slot")?;
    let product_id = optional_i64(&map, "product_id")?;
    let done = bool_or_default(&map, "done", true)?;
    let override_conflict = bool_or_default(&map, "override", false)?;

    if !skincare_service::SLOTS.contains(&slot.as_str()) {
        return Err(invalid(format!("unknown slot: {slot}")));
    }
    if product_id.is_none() && !done {
        return Err(invalid("a whole slot can only be ticked, not unticked"));
    }

    conn.begin().await.map_err(ApiError::from)?;
    let result = match product_id {
        None => {
            skincare_service::complete_slot(&mut conn, on_date, &slot, override_conflict, "manual")
                .await
        }
        Some(pid) => {
            skincare_service::set_check(
                &mut conn,
                on_date,
                pid,
                &slot,
                done,
                override_conflict,
                "manual",
            )
            .await
        }
    };
    if let Err(err) = result {
        let _ = conn.rollback().await;
        return Err(ApiError::from(err));
    }
    conn.commit().await.map_err(ApiError::from)?;
    let plan = skincare_service::plan_for(&mut conn, on_date)
        .await
        .map_err(ApiError::from)?;
    Ok(json_ok(&plan_json(plan)))
}

async fn set_note(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;
    let map = parse_body(&body)?;

    let date_str = required_string(&map, "date")?;
    let on_date = parse_date_field(&date_str)?;
    let slot = required_string(&map, "slot")?;
    if !skincare_service::SLOTS.contains(&slot.as_str()) {
        return Err(invalid(format!("unknown slot: {slot}")));
    }
    let text = string_or_default(&map, "text", "")?;

    conn.begin().await.map_err(ApiError::from)?;
    if let Err(err) =
        skincare_service::set_note(&mut conn, on_date, &slot, Some(text.as_str()), "manual").await
    {
        let _ = conn.rollback().await;
        return Err(ApiError::from(err));
    }
    conn.commit().await.map_err(ApiError::from)?;
    let plan = skincare_service::plan_for(&mut conn, on_date)
        .await
        .map_err(ApiError::from)?;
    Ok(json_ok(&plan_json(plan)))
}

// ── Face photo diary ─────────────────────────────────────────────────────────

fn upload_ext(filename: &str) -> String {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    match name.rfind('.') {
        Some(idx) if idx > 0 => name[idx..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn body_error(err: BodyReadError) -> ApiError {
    match err {
        BodyReadError::TooLarge => upload_too_large(),
        BodyReadError::Read(_) => {
            http_error(StatusCode::BAD_REQUEST, json!("Invalid multipart body"))
        }
    }
}

fn upload_too_large() -> ApiError {
    http_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!(format!(
            "File too large (max {} MB)",
            MAX_UPLOAD_BYTES / (1024 * 1024)
        )),
    )
}

async fn upload_photos(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> ApiResult<Response> {
    {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "skincare").await?;
    }
    if content_length_exceeds(&headers, MAX_UPLOAD_REQUEST_BYTES) {
        return Err(http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!("Request payload is too large"),
        ));
    }

    let static_root: PathBuf = static_dir(&state);
    let uploads_dir = static_root.join("uploads");
    let mut date_field: Option<String> = None;
    let mut note_field: Option<String> = None;
    let mut single_uploads: Vec<StagedPhoto> = Vec::new();
    let mut multi_uploads: Vec<StagedPhoto> = Vec::new();
    let mut rejection = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|err| body_error(classify_multipart_error(err)))?
    {
        if rejection.is_some() {
            drain_field(&mut field).await.map_err(body_error)?;
            continue;
        }
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "date" => {
                let bytes = read_field_capped(&mut field, 1024)
                    .await
                    .map_err(body_error)?;
                date_field = Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            "note" => {
                let bytes = read_field_capped(&mut field, 1024 * 1024)
                    .await
                    .map_err(body_error)?;
                note_field = Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            "file" | "files" => {
                let filename = field.file_name().map(|s| s.to_string()).unwrap_or_default();
                if filename.is_empty() {
                    let _ = drain_field(&mut field).await;
                } else {
                    let staged_count = single_uploads.len() + multi_uploads.len();
                    if staged_count >= MAX_PHOTOS_PER_UPLOAD {
                        return Err(http_error(
                            StatusCode::BAD_REQUEST,
                            json!(format!("Too many files (max {MAX_PHOTOS_PER_UPLOAD})")),
                        ));
                    }
                    let ext = upload_ext(&filename);
                    if !IMAGE_EXTS.contains(&ext.as_str()) {
                        let shown = if ext.is_empty() {
                            "unknown".to_string()
                        } else {
                            ext
                        };
                        // Send the rejection after the remaining bounded
                        // multipart data has been consumed, without saving it.
                        rejection = Some(http_error(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            json!(format!("Unsupported file type: {shown}")),
                        ));
                        drain_field(&mut field).await.map_err(body_error)?;
                        continue;
                    }
                    let staged = photo_upload::stage(
                        &mut field,
                        &uploads_dir,
                        &ext,
                        MAX_UPLOAD_BYTES,
                        body_error,
                    )
                    .await?;
                    if name == "file" {
                        single_uploads.push(staged);
                    } else {
                        multi_uploads.push(staged);
                    }
                }
            }
            _ => {
                let _ = drain_field(&mut field).await;
            }
        }
    }
    if let Some(err) = rejection {
        return Err(err);
    }
    let mut uploads = single_uploads;
    uploads.extend(multi_uploads);

    let Some(date_str) = date_field else {
        return Err(field_422("date", "Field required"));
    };
    let on_date = parse_date_field(&date_str)?;
    if uploads.is_empty() {
        return Err(http_error(
            StatusCode::BAD_REQUEST,
            json!("No files uploaded"),
        ));
    }

    let note = note_field.and_then(|raw| {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let mut saved: Vec<Value> = Vec::with_capacity(uploads.len());
    for item in &uploads {
        let photo =
            match skincare_service::add_photo(&mut conn, on_date, &item.file_key, note.as_deref())
                .await
            {
                Ok(photo) => photo,
                Err(err) => {
                    let _ = conn.rollback().await;
                    return Err(ApiError::from(err));
                }
            };
        saved.push(photo_item_json(&photo));
    }
    photo_upload::commit(conn, uploads, static_root).await?;
    Ok(json_response(StatusCode::CREATED, &Value::Array(saved)))
}

async fn delete_photo(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(photo_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "skincare").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let file_key = match skincare_service::delete_photo(&mut conn, photo_id).await {
        Ok(file_key) => file_key,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    let Some(file_key) = file_key else {
        let _ = conn.rollback().await;
        return Err(not_found());
    };
    conn.commit().await.map_err(ApiError::from)?;

    let static_root = static_dir(&state);
    let key = file_key.clone();
    let root = static_root.clone();
    let removed = tokio::task::spawn_blocking(move || {
        vitals_media::remove_upload_and_derivatives(&key, &root)
    })
    .await
    .unwrap_or_else(|err| Err(vitals_media::UploadPathError::Io(err.to_string())));
    if let Err(err) = removed {
        tracing::warn!("refusing to remove skincare photo {file_key}: {err}");
        return Err(ApiError::from(vitals_core::errors::CoreError::Internal(
            format!("invalid upload path: {err}"),
        )));
    }
    Ok(empty(StatusCode::NO_CONTENT))
}
