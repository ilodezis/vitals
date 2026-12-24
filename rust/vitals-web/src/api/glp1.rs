//! `/api/v1/glp1` routes (ported from `web/api/glp1.py`).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::Conn;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_therapy::glp1_service::{self, InjectionInput};

use crate::api_errors::{ensure_module, map_core_error, not_found};
use crate::auth::Authed;
use crate::http_util::{self, no_content, parse_json_object};

async fn acquire(state: &Arc<AppState>) -> Result<Conn, Response> {
    state.db.acquire().await.map_err(map_core_error)
}

async fn gate(state: &Arc<AppState>, conn: &mut Conn) -> Result<(), Response> {
    ensure_module(state, conn, "glp1")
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

fn req_i64(map: &Map<String, Value>, key: &str, wire: &str) -> Result<i64, Response> {
    let v = map.get(key).ok_or_else(|| missing(wire))?;
    if v.is_null() {
        return Err(detail(
            wire,
            "int_type",
            "Input should be a valid integer",
            Some(v),
        ));
    }
    parse_i64(v, wire)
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

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/glp1", get(read_glp1))
        .route("/glp1/injections", post(create_glp1_injection))
        .route(
            "/glp1/injections/{injection_id}",
            patch(update_glp1_injection).delete(delete_glp1_injection),
        )
        .route("/glp1/cycles", post(create_or_close_glp1_cycle))
        .route("/glp1/cycles/{cycle_id}", delete(delete_glp1_cycle))
        .route("/glp1/side-effects", post(create_glp1_side_effect))
        .route(
            "/glp1/side-effects/{effect_id}",
            delete(delete_glp1_side_effect),
        )
}

async fn read_glp1(State(state): State<Arc<AppState>>, _auth: Authed) -> Response {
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
    if let Err(e) = glp1_service::refresh_plateau_alert(&mut conn, None).await {
        let _ = conn.rollback().await;
        return map_core_error(e);
    }
    let data = match glp1_service::collect(&mut conn, None).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return map_core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        return map_core_error(e);
    }
    http_util::json(StatusCode::OK, &data)
}

async fn create_glp1_injection(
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
    let dose_mg = match req_f64(&map, "dose_mg", "doseMg") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let drug = match opt_str(&map, "drug", "drug") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site = match opt_str(&map, "site", "site") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site_x = match opt_f64(&map, "site_x", "siteX") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site_y = match opt_f64(&map, "site_y", "siteY") {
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
    let drug = match drug {
        Some(d) if !d.is_empty() => d,
        _ => match glp1_service::active_dose_phase(&mut conn, None).await {
            Ok(Some(active)) => active.drug,
            Ok(None) => match glp1_service::last_injection(&mut conn).await {
                Ok(Some(last)) => last.drug,
                Ok(None) => "Семаглутид".to_string(),
                Err(e) => {
                    let _ = conn.rollback().await;
                    return map_core_error(e);
                }
            },
            Err(e) => {
                let _ = conn.rollback().await;
                return map_core_error(e);
            }
        },
    };
    let input = InjectionInput {
        on_date: date,
        drug,
        dose_mg,
        site,
        site_x,
        site_y,
        note,
        override_,
    };
    let row = match glp1_service::log_injection(&mut conn, &input).await {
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

async fn update_glp1_injection(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(injection_id): Path<String>,
    body: Bytes,
) -> Response {
    let id = match path_id(&injection_id, "injection_id") {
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
    let date = match req_date(&map, "date", "date") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let dose_mg = match req_f64(&map, "dose_mg", "doseMg") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let drug = match req_str(&map, "drug", "drug") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site = match opt_str(&map, "site", "site") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site_x = match opt_f64(&map, "site_x", "siteX") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let site_y = match opt_f64(&map, "site_y", "siteY") {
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
    let input = InjectionInput {
        on_date: date,
        drug,
        dose_mg,
        site,
        site_x,
        site_y,
        note,
        override_,
    };
    let row = match glp1_service::update_injection(&mut conn, id, &input).await {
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

async fn delete_glp1_injection(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(injection_id): Path<String>,
) -> Response {
    let id = match path_id(&injection_id, "injection_id") {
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
    match glp1_service::delete_injection(&mut conn, id).await {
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

async fn create_or_close_glp1_cycle(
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
    let start_date = match opt_date(&map, "start_date", "startDate") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let drug = match opt_str(&map, "drug", "drug") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let dose_mg = match opt_f64(&map, "dose_mg", "doseMg") {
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
    let action = match opt_str(&map, "action", "action") {
        Ok(v) => v,
        Err(r) => return r,
    };
    // OpenAPI/Python contract names this `cycle_id` (alias `cycleId`); also
    // accept `phase_id` as a compatibility alias for the same dose-phase id.
    let cycle_id = match opt_i64(&map, "cycle_id", "cycleId") {
        Ok(Some(v)) => Some(v),
        Ok(None) => match opt_i64(&map, "phase_id", "cycleId") {
            Ok(v) => v,
            Err(r) => return r,
        },
        Err(r) => return r,
    };
    if let Err(e) = conn.begin().await {
        return map_core_error(e);
    }
    if action.as_deref() == Some("close") {
        let end = end_date.unwrap_or_else(today_local);
        let phase_id = cycle_id.filter(|v| *v != 0);
        let phase = match glp1_service::close_dose_phase(&mut conn, phase_id, end).await {
            Ok(Some(phase)) => phase,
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
        return http_util::json(StatusCode::CREATED, &json!({"id": phase.id, "ok": true}));
    }
    let Some(start_date) = start_date else {
        let _ = conn.rollback().await;
        return crate::api_errors::invalid("start_date is required").into_response();
    };
    let row = match glp1_service::add_dose_phase(
        &mut conn,
        start_date,
        drug.as_deref().unwrap_or(""),
        dose_mg.unwrap_or(0.0),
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
    http_util::json(StatusCode::CREATED, &json!({"id": row.id, "ok": true}))
}

async fn delete_glp1_cycle(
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
    match glp1_service::delete_dose_phase(&mut conn, id).await {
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

async fn create_glp1_side_effect(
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
    let severity = match req_i64(&map, "severity", "severity") {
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
    let row = match glp1_service::log_side_effect(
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

async fn delete_glp1_side_effect(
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
    match glp1_service::delete_side_effect(&mut conn, id).await {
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
