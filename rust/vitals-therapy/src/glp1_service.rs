//! GLP-1 Protocol service — injections, dose phases, side effects, plateau
//! detection and the dashboard collection.

use crate::models::{DosePhase, Glp1SideEffect, Injection};
use crate::util::{apply_ui_language, py_format_g, py_repr_str, round_to, t_fmt};
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use vitals_core::alerts_service;
use vitals_core::analytics::{exclude_ranges, fit_trend, Point};
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Severity, INJECTION_SITES};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::timeutils::{db_now, today_local};
use vitals_settings::weight_phase;
use vitals_weight::weight_service;

pub const PLATEAU_ALERT_KEY: &str = "glp1.plateau";
pub const PLATEAU_MIN_DAYS: i64 = 14;
pub const PLATEAU_SLOPE_THRESHOLD: f64 = -0.1;
pub const PLATEAU_WINDOW_DAYS: i64 = 28;
/// A slope through fewer weigh-ins, or through a shorter stretch, is day-to-day
/// water rather than a plateau.
pub const PLATEAU_MIN_WEIGH_INS: usize = 4;
pub const PLATEAU_MIN_SPAN_DAYS: i64 = 14;

// ── Injections ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct InjectionInput {
    pub on_date: Date,
    pub drug: String,
    pub dose_mg: f64,
    pub site: Option<String>,
    pub site_x: Option<f64>,
    pub site_y: Option<f64>,
    pub note: Option<String>,
    pub override_: bool,
}

impl InjectionInput {
    pub fn new(on_date: Date, drug: impl Into<String>, dose_mg: f64) -> Self {
        Self {
            on_date,
            drug: drug.into(),
            dose_mg,
            site: None,
            site_x: None,
            site_y: None,
            note: None,
            override_: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedInjection {
    pub drug: String,
    pub site: Option<String>,
    pub site_x: Option<f64>,
    pub site_y: Option<f64>,
}

/// Sanitise write-path inputs before they touch the DB.
pub fn validate_injection(
    drug: &str,
    dose_mg: Option<f64>,
    site: Option<&str>,
    site_x: Option<f64>,
    site_y: Option<f64>,
) -> CoreResult<ValidatedInjection> {
    let clean_drug = drug.trim().to_string();
    if clean_drug.is_empty() {
        return Err(CoreError::Validation("drug is required".to_string()));
    }
    let Some(dose_mg) = dose_mg else {
        return Err(CoreError::Validation(
            "dose_mg must be a positive number".to_string(),
        ));
    };
    if !dose_mg.is_finite() || dose_mg <= 0.0 {
        return Err(CoreError::Validation(
            "dose_mg must be a positive number".to_string(),
        ));
    }
    let mut clean_site = site
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if clean_site.as_deref() == Some("shoulder_left") {
        clean_site = Some("arm_left".to_string());
    } else if clean_site.as_deref() == Some("shoulder_right") {
        clean_site = Some("arm_right".to_string());
    }
    if let Some(current) = clean_site.as_deref() {
        if !INJECTION_SITES.contains(&current) {
            return Err(CoreError::Validation(format!(
                "unknown injection site: {}",
                py_repr_str(site.unwrap_or(current))
            )));
        }
    }

    let mut clean_x = None;
    let mut clean_y = None;
    if site_x.is_some() || site_y.is_some() {
        let (Some(fx), Some(fy)) = (site_x, site_y) else {
            return Err(CoreError::Validation(
                "site_x and site_y must be provided together".to_string(),
            ));
        };
        if clean_site.is_none() {
            return Err(CoreError::Validation(
                "site is required when coordinates are provided".to_string(),
            ));
        }
        if !(fx.is_finite() && fy.is_finite()) {
            return Err(CoreError::Validation(
                "site coordinates must be finite numbers".to_string(),
            ));
        }
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            return Err(CoreError::Validation(
                "site coordinates must be between 0 and 1".to_string(),
            ));
        }
        clean_x = Some(round_to(fx, 4));
        clean_y = Some(round_to(fy, 4));
    }

    Ok(ValidatedInjection {
        drug: clean_drug,
        site: clean_site,
        site_x: clean_x,
        site_y: clean_y,
    })
}

async fn fetch_injection(conn: &mut Conn, injection_id: i64) -> CoreResult<Option<Injection>> {
    let row = conn
        .query_one(
            "SELECT * FROM glp1_injections WHERE id = ?",
            vitals_core::params![injection_id],
        )
        .await?;
    row.as_ref()
        .map(crate::models::injection_from_row)
        .transpose()
}

/// A second injection on one date is nearly always the same one logged twice,
/// in the app and through MCP. It is saved only with an explicit override.
async fn refuse_same_day_injection(conn: &mut Conn, on_date: Date) -> CoreResult<()> {
    let logged = list_injections_range(conn, Some(on_date), Some(on_date), 1).await?;
    let Some(existing) = logged.first() else {
        return Ok(());
    };
    let message = i18n::t(
        "glp1.duplicate_injection",
        &[
            ("date", on_date.to_string()),
            ("dose", i18n::decimal(&py_format_g(existing.dose_mg))),
        ],
    );
    Err(CoreError::conflict(
        message.clone(),
        vec![conflict_engine::Violation::duplicate(
            Domain::Glp1.as_str(),
            message,
            json!({"injection_id": existing.id}),
        )],
    ))
}

pub async fn log_injection(conn: &mut Conn, input: &InjectionInput) -> CoreResult<Injection> {
    let validated = validate_injection(
        &input.drug,
        Some(input.dose_mg),
        input.site.as_deref(),
        input.site_x,
        input.site_y,
    )?;
    if !input.override_ {
        refuse_same_day_injection(conn, input.on_date).await?;
    }
    conflict_engine::enforce(
        conn,
        Domain::Glp1.as_str(),
        Some(json!({"drug": validated.drug, "dose_mg": input.dose_mg})),
        input.override_,
        &format!("injection:{}", input.on_date),
        false,
    )
    .await?;
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO glp1_injections (date, domain, source, drug, dose_mg, site, site_x, \
             site_y, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Date(input.on_date),
                SqlVal::from("glp1"),
                SqlVal::from("manual"),
                SqlVal::from(validated.drug.as_str()),
                SqlVal::Float(input.dose_mg),
                SqlVal::text_opt(validated.site),
                SqlVal::float_opt(validated.site_x),
                SqlVal::float_opt(validated.site_y),
                SqlVal::text_opt(input.note.clone()),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    fetch_injection(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("inserted injection not found".to_string()))
}

pub async fn list_injections(conn: &mut Conn) -> CoreResult<Vec<Injection>> {
    let rows = conn
        .query_all(
            "SELECT * FROM glp1_injections ORDER BY date DESC, id DESC",
            vec![],
        )
        .await?;
    rows.iter().map(crate::models::injection_from_row).collect()
}

/// Injections in a date range for a read surface, newest first, capped by
/// `limit` (MCP `get_glp1_logs` ordering: `date DESC`).
pub async fn list_injections_range(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> CoreResult<Vec<Injection>> {
    let mut sql = String::from("SELECT * FROM glp1_injections");
    let mut clauses: Vec<&str> = Vec::new();
    let mut params: Vec<SqlVal> = Vec::new();
    if let Some(d) = start {
        clauses.push("date >= ?");
        params.push(SqlVal::Date(d));
    }
    if let Some(d) = end {
        clauses.push("date <= ?");
        params.push(SqlVal::Date(d));
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(" ORDER BY date DESC LIMIT ?");
    params.push(SqlVal::Int(limit));
    let rows = conn.query_all(&sql, params).await?;
    rows.iter().map(crate::models::injection_from_row).collect()
}

/// Dose phases newest first (MCP `get_glp1_logs` ordering).
pub async fn list_dose_phases_desc(conn: &mut Conn) -> CoreResult<Vec<DosePhase>> {
    let rows = conn
        .query_all(
            "SELECT * FROM glp1_dose_phases ORDER BY start_date DESC",
            vec![],
        )
        .await?;
    rows.iter()
        .map(crate::models::dose_phase_from_row)
        .collect()
}

pub async fn last_injection(conn: &mut Conn) -> CoreResult<Option<Injection>> {
    let row = conn
        .query_one(
            "SELECT * FROM glp1_injections ORDER BY date DESC, id DESC LIMIT 1",
            vec![],
        )
        .await?;
    row.as_ref()
        .map(crate::models::injection_from_row)
        .transpose()
}

/// How many times each body-map site has been used.
pub fn site_frequency(injections: &[Injection]) -> BTreeMap<String, i64> {
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for injection in injections {
        if let Some(site) = injection.site.as_deref().filter(|s| !s.is_empty()) {
            *counts.entry(site.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

pub async fn update_injection(
    conn: &mut Conn,
    injection_id: i64,
    input: &InjectionInput,
) -> CoreResult<Option<Injection>> {
    if fetch_injection(conn, injection_id).await?.is_none() {
        return Ok(None);
    }
    let validated = validate_injection(
        &input.drug,
        Some(input.dose_mg),
        input.site.as_deref(),
        input.site_x,
        input.site_y,
    )?;
    conflict_engine::enforce(
        conn,
        Domain::Glp1.as_str(),
        Some(json!({"drug": validated.drug, "dose_mg": input.dose_mg})),
        input.override_,
        &format!("injection:{}", input.on_date),
        false,
    )
    .await?;
    let now = db_now();
    conn.execute(
        "UPDATE glp1_injections SET date = ?, drug = ?, dose_mg = ?, site = ?, site_x = ?, \
         site_y = ?, note = ?, updated_at = ? WHERE id = ?",
        vec![
            SqlVal::Date(input.on_date),
            SqlVal::from(validated.drug.as_str()),
            SqlVal::Float(input.dose_mg),
            SqlVal::text_opt(validated.site),
            SqlVal::float_opt(validated.site_x),
            SqlVal::float_opt(validated.site_y),
            SqlVal::text_opt(input.note.clone()),
            SqlVal::DateTime(now),
            SqlVal::Int(injection_id),
        ],
    )
    .await?;
    fetch_injection(conn, injection_id).await
}

pub async fn delete_injection(conn: &mut Conn, injection_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM glp1_injections WHERE id = ?",
            vitals_core::params![injection_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Dose phases ───────────────────────────────────────────────────────────────

pub async fn list_dose_phases(conn: &mut Conn) -> CoreResult<Vec<DosePhase>> {
    let rows = conn
        .query_all(
            "SELECT * FROM glp1_dose_phases WHERE domain = ? ORDER BY start_date ASC, id ASC",
            vitals_core::params!["glp1"],
        )
        .await?;
    rows.iter()
        .map(crate::models::dose_phase_from_row)
        .collect()
}

/// The phase covering `on_date` (today by default): start <= date and (end is
/// null or date <= end). The newest matching phase wins.
pub async fn active_dose_phase(
    conn: &mut Conn,
    on_date: Option<Date>,
) -> CoreResult<Option<DosePhase>> {
    let day = on_date.unwrap_or_else(today_local);
    let phases = list_dose_phases(conn).await?;
    let mut matched: Option<DosePhase> = None;
    for phase in phases {
        if phase.start_date <= day
            && match phase.end_date {
                None => true,
                Some(end) => day <= end,
            }
        {
            match &matched {
                Some(current) if phase.start_date < current.start_date => {}
                _ => matched = Some(phase),
            }
        }
    }
    Ok(matched)
}

/// Conflict-engine resolver: the current dose phase as a match item.
pub async fn resolve_active(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let phase = active_dose_phase(conn, None).await?;
    Ok(match phase {
        None => Vec::new(),
        Some(phase) => vec![json!({
            "drug": phase.drug,
            "dose_mg": phase.dose_mg,
            "active": true,
        })],
    })
}

pub struct Glp1Resolver;

#[async_trait::async_trait]
impl conflict_engine::DomainResolver for Glp1Resolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        resolve_active(conn).await
    }
}

/// Validate the scalar fields of a dose phase (shared by REST/MCP handlers).
pub fn validate_dose_phase_fields(drug: &str, dose_mg: f64) -> CoreResult<()> {
    if drug.trim().is_empty() {
        return Err(CoreError::Validation("drug is required".to_string()));
    }
    if !dose_mg.is_finite() || dose_mg <= 0.0 {
        return Err(CoreError::Validation(
            "dose_mg must be a positive number".to_string(),
        ));
    }
    Ok(())
}

pub async fn add_dose_phase(
    conn: &mut Conn,
    start_date: Date,
    drug: &str,
    dose_mg: f64,
    end_date: Option<Date>,
    note: Option<&str>,
) -> CoreResult<DosePhase> {
    validate_dose_phase_fields(drug, dose_mg)?;
    let drug = drug.trim();
    if let Some(end) = end_date {
        if end < start_date {
            return Err(CoreError::Validation(format!(
                "end_date is before the phase's start ({})",
                start_date
            )));
        }
    }
    let now = db_now();
    if end_date.is_none() {
        let open_rows = conn
            .query_all(
                "SELECT id, start_date FROM glp1_dose_phases WHERE domain = ? AND end_date IS NULL",
                vitals_core::params!["glp1"],
            )
            .await?;
        for row in &open_rows {
            let Some(id) = row.int("id") else { continue };
            let Some(open_start) = row.date("start_date") else {
                continue;
            };
            if open_start < start_date {
                let closed_end = start_date - 1.day();
                conn.execute(
                    "UPDATE glp1_dose_phases SET end_date = ?, updated_at = ? WHERE id = ?",
                    vitals_core::params![closed_end, now, id],
                )
                .await?;
            }
        }
    }
    let id = conn
        .insert(
            "INSERT INTO glp1_dose_phases (domain, source, start_date, end_date, drug, dose_mg, \
             note, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::from("glp1"),
                SqlVal::from("manual"),
                SqlVal::Date(start_date),
                SqlVal::date_opt(end_date),
                SqlVal::from(drug),
                SqlVal::Float(dose_mg),
                SqlVal::text_opt(note.map(|s| s.to_string())),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    let row = conn
        .query_one(
            "SELECT * FROM glp1_dose_phases WHERE id = ?",
            vitals_core::params![id],
        )
        .await?
        .ok_or_else(|| CoreError::Internal("inserted dose phase not found".to_string()))?;
    crate::models::dose_phase_from_row(&row)
}

/// Close a dose phase (the REST `cycles` close action and MCP `close_phase`
/// entry): `phase_id` targets a specific phase (REST calls it `cycle_id`), or
/// `None` picks the phase covering today. Validates `end_date` against the
/// phase start so both surfaces reject the same bad payloads and return the
/// same updated row. `Ok(None)` means no matching phase exists.
pub async fn close_dose_phase(
    conn: &mut Conn,
    phase_id: Option<i64>,
    end_date: Date,
) -> CoreResult<Option<DosePhase>> {
    let phase = match phase_id {
        Some(id) => {
            let row = conn
                .query_one(
                    "SELECT * FROM glp1_dose_phases WHERE id = ?",
                    vitals_core::params![id],
                )
                .await?;
            row.as_ref()
                .map(crate::models::dose_phase_from_row)
                .transpose()?
        }
        None => active_dose_phase(conn, None).await?,
    };
    let Some(phase) = phase else {
        return Ok(None);
    };
    if end_date < phase.start_date {
        return Err(CoreError::Validation(format!(
            "end_date is before the phase's start ({})",
            phase.start_date
        )));
    }
    conn.execute(
        "UPDATE glp1_dose_phases SET end_date = ?, updated_at = ? WHERE id = ?",
        vitals_core::params![end_date, db_now(), phase.id],
    )
    .await?;
    let row = conn
        .query_one(
            "SELECT * FROM glp1_dose_phases WHERE id = ?",
            vitals_core::params![phase.id],
        )
        .await?;
    row.as_ref()
        .map(crate::models::dose_phase_from_row)
        .transpose()
}

pub async fn delete_dose_phase(conn: &mut Conn, phase_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM glp1_dose_phases WHERE id = ?",
            vitals_core::params![phase_id],
        )
        .await?;
    Ok(affected > 0)
}

/// Phases shaped for the weight chart's GLP-1 colour overlay.
pub async fn dose_phase_overlays(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let phases = list_dose_phases(conn).await?;
    Ok(phases
        .into_iter()
        .map(|phase| {
            let label = format!(
                "{} {} {}",
                phase.drug,
                py_format_g(phase.dose_mg),
                i18n::t("common.mg", &[])
            );
            json!({
                "start": phase.start_date.to_string(),
                "end": phase.end_date.map(|d| d.to_string()),
                "drug": phase.drug,
                "dose_mg": phase.dose_mg,
                "label": label,
            })
        })
        .collect())
}

// ── Side effects ──────────────────────────────────────────────────────────────

pub async fn log_side_effect(
    conn: &mut Conn,
    on_date: Date,
    effect_type: &str,
    severity: i64,
    note: Option<&str>,
) -> CoreResult<Glp1SideEffect> {
    let clean_type = effect_type.trim();
    if clean_type.is_empty() {
        return Err(CoreError::Validation("effect_type is required".to_string()));
    }
    if !(1..=5).contains(&severity) {
        return Err(CoreError::Validation(
            "severity must be between 1 and 5".to_string(),
        ));
    }
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO glp1_side_effects (date, domain, source, effect_type, severity, note, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Date(on_date),
                SqlVal::from("glp1"),
                SqlVal::from("manual"),
                SqlVal::from(clean_type),
                SqlVal::Int(severity),
                SqlVal::text_opt(note.map(|s| s.to_string())),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    let row = conn
        .query_one(
            "SELECT * FROM glp1_side_effects WHERE id = ?",
            vitals_core::params![id],
        )
        .await?
        .ok_or_else(|| CoreError::Internal("inserted side effect not found".to_string()))?;
    crate::models::glp1_side_effect_from_row(&row)
}

pub async fn list_side_effects(conn: &mut Conn) -> CoreResult<Vec<Glp1SideEffect>> {
    let rows = conn
        .query_all(
            "SELECT * FROM glp1_side_effects ORDER BY date DESC, id DESC",
            vec![],
        )
        .await?;
    rows.iter()
        .map(crate::models::glp1_side_effect_from_row)
        .collect()
}

/// Side effects in a date range for a read surface, newest first, capped by
/// `limit` (MCP `get_glp1_logs` ordering: `date DESC`).
pub async fn list_side_effects_range(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> CoreResult<Vec<Glp1SideEffect>> {
    let mut sql = String::from("SELECT * FROM glp1_side_effects");
    let mut clauses: Vec<&str> = Vec::new();
    let mut params: Vec<SqlVal> = Vec::new();
    if let Some(d) = start {
        clauses.push("date >= ?");
        params.push(SqlVal::Date(d));
    }
    if let Some(d) = end {
        clauses.push("date <= ?");
        params.push(SqlVal::Date(d));
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(" ORDER BY date DESC LIMIT ?");
    params.push(SqlVal::Int(limit));
    let rows = conn.query_all(&sql, params).await?;
    rows.iter()
        .map(crate::models::glp1_side_effect_from_row)
        .collect()
}

pub async fn delete_side_effect(conn: &mut Conn, effect_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM glp1_side_effects WHERE id = ?",
            vitals_core::params![effect_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Plateau detection ─────────────────────────────────────────────────────────

/// Pure read: is the current dose plateaued? Never while the weight is being
/// held on purpose.
pub async fn evaluate_plateau(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<Option<Value>> {
    if weight_phase::get(conn).await?.is_maintain() {
        return Ok(None);
    }
    let today = on_date.unwrap_or_else(today_local);
    let Some(phase) = active_dose_phase(conn, Some(today)).await? else {
        return Ok(None);
    };
    let days_on_dose = (today - phase.start_date).get_days() as i64;
    if days_on_dose < PLATEAU_MIN_DAYS {
        return Ok(None);
    }
    let window_start = std::cmp::max(phase.start_date, today - (PLATEAU_WINDOW_DAYS - 1).days());
    let weights =
        weight_service::list_active_weights(conn, Some(window_start), Some(today)).await?;
    let points: Vec<Point> = weights.iter().map(|w| (w.date, w.weight_kg)).collect();
    let ranges = weight_service::noise_ranges(conn).await?;
    let points = exclude_ranges(&points, &ranges);
    let span_days = match (points.first(), points.last()) {
        (Some(first), Some(last)) => i64::from((last.0 - first.0).get_days()),
        _ => 0,
    };
    if points.len() < PLATEAU_MIN_WEIGH_INS || span_days < PLATEAU_MIN_SPAN_DAYS {
        return Ok(None);
    }
    let Some(trend) = fit_trend(&points, None) else {
        return Ok(None);
    };
    if trend.slope_per_week() >= PLATEAU_SLOPE_THRESHOLD {
        Ok(Some(json!({
            "drug": phase.drug,
            "dose_mg": phase.dose_mg,
            "days_on_dose": days_on_dose,
            "slope_per_week": round_to(trend.slope_per_week(), 3),
            "window_start": window_start.to_string(),
            "window_days": (today - window_start).get_days() as i64 + 1,
            "weigh_ins": trend.n as i64,
        })))
    } else {
        Ok(None)
    }
}

fn plateau_message(drug: &str, dose_mg: f64, window_days: i64, slope: f64) -> String {
    t_fmt(
        "alert.glp1_plateau",
        &[
            ("drug", drug.to_string()),
            ("dose", dose_mg.to_string()),
            ("days", window_days.to_string()),
            ("slope", slope.to_string()),
        ],
    )
}

/// Raise a `note` alert while the current dose is plateaued; resolve it once
/// progress resumes (or the dose changes).
pub async fn refresh_plateau_alert(
    conn: &mut Conn,
    on_date: Option<Date>,
) -> CoreResult<Option<DbRow>> {
    let context = evaluate_plateau(conn, on_date).await?;
    if let Some(context) = context {
        if alerts_service::was_dismissed_today(conn, PLATEAU_ALERT_KEY, "", None).await? {
            return Ok(None);
        }
        let drug = context
            .get("drug")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let dose_mg = context
            .get("dose_mg")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let window_days = context
            .get("window_days")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let slope = context
            .get("slope_per_week")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let message = plateau_message(drug, dose_mg, window_days, slope);
        let row = alerts_service::raise_alert(
            conn,
            Domain::Glp1.as_str(),
            Severity::Note.as_str(),
            &message,
            PLATEAU_ALERT_KEY,
            "",
            false,
        )
        .await?;
        return Ok(Some(row));
    }
    alerts_service::resolve_by_key(conn, PLATEAU_ALERT_KEY, "").await
}

/// Switch the weight phase and re-judge the plateau at once, so holding the
/// weight does not leave yesterday's alert hanging until the morning job.
pub async fn change_weight_phase(
    conn: &mut Conn,
    phase: &weight_phase::WeightPhase,
) -> CoreResult<()> {
    weight_phase::set(conn, phase).await?;
    if phase.is_maintain() {
        alerts_service::resolve_by_key(conn, PLATEAU_ALERT_KEY, "").await?;
    }
    Ok(())
}

/// Daily plateau job body (the scheduler owns the transaction).
pub async fn plateau_job(conn: &mut Conn) -> CoreResult<()> {
    let lang = apply_ui_language(conn).await;
    i18n::with_lang(lang, async {
        refresh_plateau_alert(conn, None).await?;
        Ok(())
    })
    .await
}

/// Convenience job entry point that owns the connection/transaction.
pub async fn plateau_job_db(db: &vitals_core::db::Db) -> CoreResult<()> {
    let mut conn = db.acquire().await?;
    conn.begin().await?;
    let result = plateau_job(&mut conn).await;
    match result {
        Ok(()) => {
            conn.commit().await?;
            Ok(())
        }
        Err(err) => {
            let _ = conn.rollback().await;
            Err(err)
        }
    }
}

// ── Full view collection for API / UI ─────────────────────────────────────────

pub const SITE_TO_FRONTEND: &[(&str, &str)] = &[
    ("arm_left", "shoulder_left"),
    ("arm_right", "shoulder_right"),
    ("shoulder_left", "shoulder_left"),
    ("shoulder_right", "shoulder_right"),
    ("abdomen_left", "abdomen_left"),
    ("abdomen_right", "abdomen_right"),
    ("thigh_left", "thigh_left"),
    ("thigh_right", "thigh_right"),
];

pub const FRONTEND_SITES: &[&str] = &[
    "shoulder_left",
    "shoulder_right",
    "abdomen_left",
    "abdomen_right",
    "thigh_left",
    "thigh_right",
];

fn site_to_frontend(site: Option<&str>) -> Option<String> {
    let site = site.filter(|s| !s.is_empty())?;
    Some(
        SITE_TO_FRONTEND
            .iter()
            .find(|(key, _)| *key == site)
            .map(|(_, frontend)| (*frontend).to_string())
            .unwrap_or_else(|| site.to_string()),
    )
}

/// Collect everything needed by the GLP-1 screen in one round-trip.
pub async fn collect(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<Value> {
    let today = on_date.unwrap_or_else(today_local);
    let active_phase = active_dose_phase(conn, Some(today)).await?;
    let injections = list_injections(conn).await?;
    let last_inj = injections.first().cloned();
    let phases = list_dose_phases(conn).await?;
    let side_effects = list_side_effects(conn).await?;

    let drug = active_phase
        .as_ref()
        .map(|p| p.drug.clone())
        .or_else(|| last_inj.as_ref().map(|i| i.drug.clone()));
    let dose_mg = active_phase
        .as_ref()
        .map(|p| p.dose_mg)
        .or_else(|| last_inj.as_ref().map(|i| i.dose_mg));
    let since_date = active_phase
        .as_ref()
        .map(|p| p.start_date)
        .or_else(|| last_inj.as_ref().map(|i| i.date));
    let since_iso = since_date.map(|d| d.to_string());
    let day_on_dose = active_phase
        .as_ref()
        .map(|p| std::cmp::max(1, (today - p.start_date).get_days() as i64 + 1));

    let cycle = match &last_inj {
        Some(last) => {
            let next_date = last.date + 7.days();
            let days_to_next = (next_date - today).get_days() as i64;
            json!({
                "lastIso": last.date.to_string(),
                "nextIso": next_date.to_string(),
                "daysToNext": days_to_next,
                "overdue": days_to_next < 0,
                "unscheduled": false,
            })
        }
        None => json!({
            "lastIso": Value::Null,
            "nextIso": Value::Null,
            "daysToNext": Value::Null,
            "overdue": false,
            "unscheduled": true,
        }),
    };

    let mut phases_sorted = phases.clone();
    phases_sorted.sort_by_key(|p| p.start_date);
    let mut dose_phases_list = Vec::with_capacity(phases_sorted.len());
    for phase in &phases_sorted {
        let to_date = phase.end_date.unwrap_or(today);
        dose_phases_list.push(json!({
            "id": phase.id,
            "fromIso": phase.start_date.to_string(),
            "toIso": to_date.to_string(),
            "open": phase.end_date.is_none(),
            "doseMg": phase.dose_mg,
            "drug": phase.drug,
            "note": phase.note,
        }));
    }

    let start_trend = phases_sorted
        .first()
        .map(|p| p.start_date)
        .unwrap_or_else(|| today - 90.days());
    let weights = weight_service::list_active_weights(conn, Some(start_trend), Some(today)).await?;
    let trend: Vec<Value> = weights
        .iter()
        .map(|w| {
            json!({
                "date": w.date.to_string(),
                "kg": w.weight_kg,
            })
        })
        .collect();

    let delta_on_dose_kg = match &active_phase {
        Some(phase) => {
            let window = weight_service::PhaseWindow {
                start_date: Some(phase.start_date),
                end_date: phase.end_date,
            };
            weight_service::dose_phase_delta(conn, &window, Some(&weights), Some(today)).await?
        }
        None => None,
    };

    let mut site_labels = Map::new();
    for site in FRONTEND_SITES {
        site_labels.insert(
            (*site).to_string(),
            Value::String(i18n::t(&format!("app.site.{site}"), &[])),
        );
    }

    let mut inj_list = Vec::with_capacity(injections.len());
    for injection in &injections {
        inj_list.push(json!({
            "id": injection.id,
            "dateIso": injection.date.to_string(),
            "site": site_to_frontend(injection.site.as_deref()),
            "siteX": injection.site_x,
            "siteY": injection.site_y,
            "doseMg": injection.dose_mg,
            "drug": injection.drug,
            "note": injection.note,
        }));
    }

    let mut se_list = Vec::with_capacity(side_effects.len());
    for effect in &side_effects {
        se_list.push(json!({
            "id": effect.id,
            "dateIso": effect.date.to_string(),
            "name": effect.effect_type,
            "severity": effect.severity,
            "note": effect.note,
        }));
    }

    Ok(json!({
        "drug": drug,
        "doseMg": dose_mg,
        "sinceIso": since_iso,
        "dayOnDose": day_on_dose,
        "deltaOnDoseKg": delta_on_dose_kg,
        "cycle": cycle,
        "dosePhases": dose_phases_list,
        "trend": trend,
        "siteLabels": Value::Object(site_labels),
        "injections": inj_list,
        "sideEffects": se_list,
    }))
}
