//! `/api/v1/hrt` routes (ported from `web/api/hrt.py`).

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::Router;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::db::Conn;
use vitals_core::enums::{CYCLE_KINDS, DOSE_UNITS};
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_therapy::hrt_cycle_service;
use vitals_therapy::hrt_service::{self, HrtDoseInput, HrtDosePatch};
use vitals_therapy::hrt_template_service;

const MAX_START_WEEK: f64 = 520.0;

use crate::api_errors::{ensure_module, invalid, map_core_error, not_found};
use crate::auth::Authed;
use crate::http_util::{self, no_content, parse_json_object};

async fn acquire(state: &Arc<AppState>) -> Result<Conn, Response> {
    state.db.acquire().await.map_err(map_core_error)
}

async fn gate(state: &Arc<AppState>, conn: &mut Conn) -> Result<(), Response> {
    ensure_module(state, conn, "hrt")
        .await
        .map_err(|e| e.into_response())
}

fn detail(field: &str, kind: &str, msg: &str, input: Option<&Value>) -> Response {
    let mut item = Map::new();
    item.insert("type".into(), json!(kind));
    item.insert("loc".into(), json!(["body", field]));
    item.insert("msg".into(), json!(msg));
    if let Some(v) = input {
        item.insert("input".into(), v.clone());
    }
    http_util::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [Value::Object(item)]}),
    )
}

fn missing(field: &str) -> Response {
    detail(field, "missing", "Field required", None)
}

fn parse_date_value(v: &Value, wire: &str) -> Result<Date, Response> {
    let Some(s) = v.as_str() else {
        return Err(detail(
            wire,
            "date_type",
            "Input should be a valid date",
            Some(v),
        ));
    };
    Date::strptime("%Y-%m-%d", s).map_err(|_| {
        detail(
            wire,
            "date_from_datetime_parsing",
            "Input should be a valid date",
            Some(v),
        )
    })
}

fn req_date(map: &Map<String, Value>, key: &str, wire: &str) -> Result<Date, Response> {
    let v = map.get(key).ok_or_else(|| missing(wire))?;
    if v.is_null() {
        return Err(detail(
            wire,
            "date_type",
            "Input should be a valid date",
            Some(v),
        ));
    }
    parse_date_value(v, wire)
}

fn opt_date(map: &Map<String, Value>, key: &str, wire: &str) -> Result<Option<Date>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_date_value(v, wire).map(Some),
    }
}

fn req_str(map: &Map<String, Value>, key: &str, wire: &str) -> Result<String, Response> {
    let v = map.get(key).ok_or_else(|| missing(wire))?;
    match v.as_str() {
        Some(s) => Ok(s.to_string()),
        None => Err(detail(
            wire,
            "string_type",
            "Input should be a valid string",
            Some(v),
        )),
    }
}

fn opt_str(map: &Map<String, Value>, key: &str, wire: &str) -> Result<Option<String>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_str() {
            Some(s) => Ok(Some(s.to_string())),
            None => Err(detail(
                wire,
                "string_type",
                "Input should be a valid string",
                Some(v),
            )),
        },
    }
}

fn parse_f64(v: &Value, wire: &str) -> Result<f64, Response> {
    v.as_f64().ok_or_else(|| {
        detail(
            wire,
            "float_parsing",
            "Input should be a valid number",
            Some(v),
        )
    })
}

fn req_f64(map: &Map<String, Value>, key: &str, wire: &str) -> Result<f64, Response> {
    let v = map.get(key).ok_or_else(|| missing(wire))?;
    if v.is_null() {
        return Err(detail(
            wire,
            "float_type",
            "Input should be a valid number",
            Some(v),
        ));
    }
    parse_f64(v, wire)
}

fn opt_f64(map: &Map<String, Value>, key: &str, wire: &str) -> Result<Option<f64>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_f64(v, wire).map(Some),
    }
}

fn parse_i64(v: &Value, wire: &str) -> Result<i64, Response> {
    if let Some(i) = v.as_i64() {
        return Ok(i);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f.fract() == 0.0 {
            return Ok(f as i64);
        }
    }
    Err(detail(
        wire,
        "int_parsing",
        "Input should be a valid integer",
        Some(v),
    ))
}

fn opt_i64(map: &Map<String, Value>, key: &str, wire: &str) -> Result<Option<i64>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_i64(v, wire).map(Some),
    }
}

fn opt_bool(
    map: &Map<String, Value>,
    key: &str,
    wire: &str,
    default: bool,
) -> Result<bool, Response> {
    match map.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(v) => Err(detail(
            wire,
            "bool_type",
            "Input should be a valid boolean",
            Some(v),
        )),
    }
}

fn path_id(raw: &str, wire: &str) -> Result<i64, Response> {
    raw.parse::<i64>().map_err(|_| {
        http_util::json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{
                "type": "int_parsing",
                "loc": ["path", wire],
                "msg": "Input should be a valid integer",
                "input": raw,
            }]}),
        )
    })
}

fn query_i64(params: &HashMap<String, String>, key: &str, default: i64) -> Result<i64, Response> {
    match params.get(key) {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| {
            http_util::json(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({"detail": [{
                    "type": "int_parsing",
                    "loc": ["query", key],
                    "msg": "Input should be a valid integer",
                    "input": raw,
                }]}),
            )
        }),
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/hrt", get(read_hrt))
        .route("/hrt/release", get(read_hrt_release))
        .route("/hrt/doses", post(create_hrt_dose))
        .route(
            "/hrt/doses/{dose_id}",
            patch(update_hrt_dose).delete(delete_hrt_dose),
        )
        .route("/hrt/cycles", post(create_hrt_cycle))
        .route("/hrt/cycles/{cycle_id}/close", post(close_hrt_cycle))
        .route("/hrt/cycles/{cycle_id}", delete(delete_hrt_cycle))
        .route("/hrt/cycles/{cycle_id}/items", post(create_hrt_cycle_item))
        .route(
            "/hrt/cycle-items/{item_id}",
            patch(update_hrt_cycle_item).delete(delete_hrt_cycle_item),
        )
        .route(
            "/hrt/cycles/{cycle_id}/save-template",
            post(save_hrt_cycle_template),
        )
        .route("/hrt/templates/import", post(import_hrt_template))
        .route(
            "/hrt/templates/{template_id}/create-cycle",
            post(create_cycle_from_hrt_template),
        )
        .route(
            "/hrt/templates/{template_id}/export",
            get(export_hrt_template),
        )
        .route("/hrt/templates/{template_id}", delete(delete_hrt_template))
        .route("/hrt/side-effects", post(create_hrt_side_effect))
        .route(
            "/hrt/side-effects/{effect_id}",
            delete(delete_hrt_side_effect),
        )
}

async fn read_hrt(State(state): State<Arc<AppState>>, _auth: Authed) -> Response {
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let data = match hrt_service::collect(&mut conn, None).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    let mut view = match data {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    view.insert("units".into(), json!(DOSE_UNITS));
    view.insert("cycleKinds".into(), json!(CYCLE_KINDS));
    http_util::json(StatusCode::OK, &Value::Object(view))
}

async fn read_hrt_release(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let days_back = match query_i64(&params, "days_back", 30) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let days_forward = match query_i64(&params, "days_forward", 60) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let today = today_local();
    let start = today - days_back.days();
    let end = today + days_forward.days();
    let series = match hrt_cycle_service::release_series(&mut conn, start, end, 1, true, None).await
    {
        Ok(v) => v,
        Err(e) => return map_core_error(e),
    };
    http_util::json(
        StatusCode::OK,
        &json!({"series": series, "today": today.strftime("%Y-%m-%d").to_string()}),
    )
}

async fn create_hrt_dose(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> Response {
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let date = match req_date(&map, "date", "date") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let compound_key = match req_str(&map, "compound_key", "compoundKey") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let dose = match opt_f64(&map, "dose", "dose") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let unit = match opt_str(&map, "unit", "unit") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let volume_ml = match opt_f64(&map, "volume_ml", "volumeMl") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let concentration_mg_ml = match opt_f64(&map, "concentration_mg_ml", "concentrationMgMl") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let brand = match opt_str(&map, "brand", "brand") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let lab = match opt_str(&map, "lab", "lab") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let batch = match opt_str(&map, "batch", "batch") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site = match opt_str(&map, "site", "site") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let note = match opt_str(&map, "note", "note") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let override_ = match opt_bool(&map, "override", "override", false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let mut input = HrtDoseInput::new(compound_key, date);
    input.dose = dose;
    input.unit = unit;
    input.volume_ml = volume_ml;
    input.concentration_mg_ml = concentration_mg_ml;
    input.brand = brand;
    input.lab = lab;
    input.batch = batch;
    input.site = site;
    input.note = note;
    input.override_ = override_;
    let row = match hrt_service::log_dose(&mut conn, &input).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn update_hrt_dose(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(dose_id): Path<String>,
    body: Bytes,
) -> Response {
    let id = match path_id(&dose_id, "dose_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let date = match opt_date(&map, "date", "date") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let compound_key = match opt_str(&map, "compound_key", "compoundKey") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let dose = match opt_f64(&map, "dose", "dose") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let unit = match opt_str(&map, "unit", "unit") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let volume_present = map.contains_key("volume_ml");
    let volume_ml = match opt_f64(&map, "volume_ml", "volumeMl") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let concentration_present = map.contains_key("concentration_mg_ml");
    let concentration_mg_ml = match opt_f64(&map, "concentration_mg_ml", "concentrationMgMl") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let brand_present = map.contains_key("brand");
    let brand = match opt_str(&map, "brand", "brand") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let lab_present = map.contains_key("lab");
    let lab = match opt_str(&map, "lab", "lab") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let batch_present = map.contains_key("batch");
    let batch = match opt_str(&map, "batch", "batch") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site_present = map.contains_key("site");
    let site = match opt_str(&map, "site", "site") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let note_present = map.contains_key("note");
    let note = match opt_str(&map, "note", "note") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let override_ = match opt_bool(&map, "override", "override", false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let patch = HrtDosePatch {
        compound_key,
        on_date: date,
        dose,
        unit,
        volume_ml: if volume_present {
            Some(volume_ml)
        } else {
            None
        },
        concentration_mg_ml: if concentration_present {
            Some(concentration_mg_ml)
        } else {
            None
        },
        brand: if brand_present { Some(brand) } else { None },
        lab: if lab_present { Some(lab) } else { None },
        batch: if batch_present { Some(batch) } else { None },
        site: if site_present { Some(site) } else { None },
        note: if note_present { Some(note) } else { None },
        override_,
    };
    let row = match hrt_service::update_dose_patch(&mut conn, id, &patch).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return not_found().into_response();
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::OK, &json!({"id": row.id}))
}

async fn delete_hrt_dose(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(dose_id): Path<String>,
) -> Response {
    let id = match path_id(&dose_id, "dose_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    match hrt_service::delete_dose(&mut conn, id).await {
        Ok(true) => {
            if let Err(e) = conn.commit().await {
                return map_core_error(e);
            }
            no_content()
        }
        Ok(false) => {
            let _ = conn.rollback().await;
            not_found().into_response()
        }
        Err(e) => {
            let _ = conn.rollback().await;
            map_core_error(e)
        }
    }
}

async fn create_hrt_cycle(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> Response {
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let kind = match req_str(&map, "kind", "kind") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let start_date = match req_date(&map, "start_date", "startDate") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = match opt_str(&map, "name", "name") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let end_date = match opt_date(&map, "end_date", "endDate") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let note = match opt_str(&map, "note", "note") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_cycle_service::add_cycle(
        &mut conn,
        &kind,
        start_date,
        name.as_deref(),
        end_date,
        note.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn close_hrt_cycle(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(cycle_id): Path<String>,
    body: Bytes,
) -> Response {
    let id = match path_id(&cycle_id, "cycle_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let end_date = match opt_date(&map, "end_date", "endDate") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let end = end_date.unwrap_or_else(today_local);
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_cycle_service::close_cycle(&mut conn, id, end).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return not_found().into_response();
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::OK, &json!({"id": row.id}))
}

async fn delete_hrt_cycle(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(cycle_id): Path<String>,
) -> Response {
    let id = match path_id(&cycle_id, "cycle_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    match hrt_cycle_service::delete_cycle(&mut conn, id).await {
        Ok(true) => {
            if let Err(e) = conn.commit().await {
                return map_core_error(e);
            }
            no_content()
        }
        Ok(false) => {
            let _ = conn.rollback().await;
            not_found().into_response()
        }
        Err(e) => {
            let _ = conn.rollback().await;
            map_core_error(e)
        }
    }
}

async fn create_hrt_cycle_item(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(cycle_id): Path<String>,
    body: Bytes,
) -> Response {
    let cycle_id = match path_id(&cycle_id, "cycle_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let compound_key = match req_str(&map, "compound_key", "compoundKey") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let dose = match req_f64(&map, "dose", "dose") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let interval_days = match req_f64(&map, "interval_days", "intervalDays") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let duration_days = match opt_i64(&map, "duration_days", "durationDays") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let start_week = match opt_f64(&map, "start_week", "startWeek") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let unit = match opt_str(&map, "unit", "unit") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let note = match opt_str(&map, "note", "note") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let week = match start_week {
        Some(w) => {
            if !w.is_finite() || w < 1.0 || w > MAX_START_WEEK || w.fract() != 0.0 {
                return invalid("start_week must be a whole number between 1 and 520")
                    .into_response();
            }
            Some(w)
        }
        None => None,
    };
    let offset_days = match week {
        Some(w) => ((w - 1.0) * 7.0) as i64,
        None => 0,
    };
    let mut seg = Map::new();
    seg.insert("dose".into(), json!(dose));
    seg.insert("interval_days".into(), json!(interval_days));
    if let Some(d) = duration_days.filter(|d| *d != 0) {
        seg.insert("duration_days".into(), json!(d));
    }
    let schedule = Value::Array(vec![Value::Object(seg)]);
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle_id,
        &compound_key,
        &schedule,
        unit.as_deref(),
        offset_days,
        note.as_deref(),
    )
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return not_found().into_response();
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn update_hrt_cycle_item(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(item_id): Path<String>,
    body: Bytes,
) -> Response {
    let item_id = match path_id(&item_id, "item_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let dose = match opt_f64(&map, "dose", "dose") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let interval_days = match opt_f64(&map, "interval_days", "intervalDays") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let duration_days = match opt_i64(&map, "duration_days", "durationDays") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let start_week = match opt_f64(&map, "start_week", "startWeek") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let unit_present = map.contains_key("unit");
    let unit = match opt_str(&map, "unit", "unit") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let note_present = map.contains_key("note");
    let note = match opt_str(&map, "note", "note") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let offset = match start_week {
        Some(w) => {
            if !w.is_finite() || w < 1.0 || w > MAX_START_WEEK || w.fract() != 0.0 {
                return invalid("start_week must be a whole number between 1 and 520")
                    .into_response();
            }
            Some(((w - 1.0) * 7.0) as i64)
        }
        None => None,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let has_schedule_patch = dose.is_some() || interval_days.is_some() || duration_days.is_some();
    let schedule = if has_schedule_patch {
        let mut seg =
            match hrt_cycle_service::update_cycle_item(&mut conn, item_id, None, None, None, None)
                .await
            {
                Ok(Some(item)) => item
                    .schedule
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                Ok(None) => {
                    let _ = conn.rollback().await;
                    return not_found().into_response();
                }
                Err(e) => {
                    let _ = conn.rollback().await;
                    return map_core_error(e);
                }
            };
        if let Some(d) = dose {
            seg.insert("dose".into(), json!(d));
        }
        if let Some(iv) = interval_days {
            seg.insert("interval_days".into(), json!(iv));
        }
        if let Some(dur) = duration_days {
            if dur == 0 {
                seg.remove("duration_days");
            } else {
                seg.insert("duration_days".into(), json!(dur));
            }
        }
        if !seg.contains_key("dose") || !seg.contains_key("interval_days") {
            let _ = conn.rollback().await;
            return invalid("dose and interval_days are required for schedule updates")
                .into_response();
        }
        Some(Value::Array(vec![Value::Object(seg)]))
    } else {
        None
    };
    let unit_arg = if unit_present { unit.as_deref() } else { None };
    let note_arg = if note_present { note.as_deref() } else { None };
    let row = match hrt_cycle_service::update_cycle_item(
        &mut conn,
        item_id,
        schedule.as_ref(),
        unit_arg,
        offset,
        note_arg,
    )
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return not_found().into_response();
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::OK, &json!({"id": row.id}))
}

async fn delete_hrt_cycle_item(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(item_id): Path<String>,
) -> Response {
    let id = match path_id(&item_id, "item_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    match hrt_cycle_service::delete_cycle_item(&mut conn, id).await {
        Ok(true) => {
            if let Err(e) = conn.commit().await {
                return map_core_error(e);
            }
            no_content()
        }
        Ok(false) => {
            let _ = conn.rollback().await;
            not_found().into_response()
        }
        Err(e) => {
            let _ = conn.rollback().await;
            map_core_error(e)
        }
    }
}

async fn save_hrt_cycle_template(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(cycle_id): Path<String>,
    body: Bytes,
) -> Response {
    let cycle_id = match path_id(&cycle_id, "cycle_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let name = match req_str(&map, "name", "name") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_template_service::save_cycle_as_template(&mut conn, cycle_id, &name, None)
        .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return not_found().into_response();
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn create_cycle_from_hrt_template(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(template_id): Path<String>,
    body: Bytes,
) -> Response {
    let template_id = match path_id(&template_id, "template_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let start_date = match req_date(&map, "start_date", "startDate") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = match opt_str(&map, "name", "name") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_template_service::create_cycle_from_template(
        &mut conn,
        template_id,
        start_date,
        name.as_deref(),
    )
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return not_found().into_response();
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn delete_hrt_template(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(template_id): Path<String>,
) -> Response {
    let id = match path_id(&template_id, "template_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    match hrt_template_service::delete_template(&mut conn, id).await {
        Ok(true) => {
            if let Err(e) = conn.commit().await {
                return map_core_error(e);
            }
            no_content()
        }
        Ok(false) => {
            let _ = conn.rollback().await;
            not_found().into_response()
        }
        Err(e) => {
            let _ = conn.rollback().await;
            map_core_error(e)
        }
    }
}

async fn export_hrt_template(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(template_id): Path<String>,
) -> Response {
    let id = match path_id(&template_id, "template_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    match hrt_template_service::get_template(&mut conn, id).await {
        Ok(Some(template)) => {
            let payload = hrt_template_service::export_template(&template);
            http_util::json(StatusCode::OK, &payload)
        }
        Ok(None) => not_found().into_response(),
        Err(e) => map_core_error(e),
    }
}

async fn import_hrt_template(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> Response {
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let payload = match req_str(&map, "payload", "payload") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_template_service::import_template(&mut conn, payload).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn create_hrt_side_effect(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> Response {
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let date = match req_date(&map, "date", "date") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let effect_type = match req_str(&map, "effect_type", "effectType") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let severity = match opt_i64(&map, "severity", "severity") {
        Ok(Some(v)) => v,
        Ok(None) => return missing("severity"),
        Err(r) => return r,
    };
    let note = match opt_str(&map, "note", "note") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    let row = match hrt_service::log_side_effect(
        &mut conn,
        date,
        &effect_type,
        severity,
        note.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::CREATED, &json!({"id": row.id}))
}

async fn delete_hrt_side_effect(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(effect_id): Path<String>,
) -> Response {
    let id = match path_id(&effect_id, "effect_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match acquire(&state).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = gate(&state, &mut conn).await {
        return r;
    }
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    match hrt_service::delete_side_effect(&mut conn, id).await {
        Ok(true) => {
            if let Err(e) = conn.commit().await {
                return map_core_error(e);
            }
            no_content()
        }
        Ok(false) => {
            let _ = conn.rollback().await;
            not_found().into_response()
        }
        Err(e) => {
            let _ = conn.rollback().await;
            map_core_error(e)
        }
    }
}
