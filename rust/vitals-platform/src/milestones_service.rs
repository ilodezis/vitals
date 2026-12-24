//! Milestones (goal cards) service — module 10.
//!
//! Goal cards are simple config rows (name, related domain, optional numeric
//! target + deadline, status). A weight-domain goal with a numeric target
//! computes live progress against the latest active weight; body-composition
//! goals read the latest body-fat reading. Ported from
//! `vitals/services/milestones_service.py`.

use jiff::civil::{Date, DateTime};
use serde_json::{json, Value};
use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::enums::MILESTONE_STATUSES;
use vitals_core::timeutils::{db_now, today_local};
use vitals_core::{params, CoreError, CoreResult};
use vitals_settings::modules_service;
use vitals_weight::body_scan_service;
use vitals_weight::weight_service;

use crate::util;

#[derive(Debug, Clone)]
pub struct Milestone {
    pub id: i64,
    pub domain: String,
    pub name: String,
    pub target_value: Option<f64>,
    pub target_unit: Option<String>,
    pub deadline: Option<Date>,
    pub status: String,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

impl Milestone {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        let id = row
            .int("id")
            .ok_or_else(|| CoreError::Internal("milestone row missing id".to_string()))?;
        Ok(Self {
            id,
            domain: row.str("domain").unwrap_or_else(|| "weight".to_string()),
            name: row.str("name").unwrap_or_default(),
            target_value: row.opt_float("target_value"),
            target_unit: row.opt_str("target_unit"),
            deadline: row.opt_date("deadline"),
            status: row.str("status").unwrap_or_else(|| "active".to_string()),
            note: row.opt_str("note"),
            created_at: row.opt_datetime("created_at"),
            updated_at: row.opt_datetime("updated_at"),
        })
    }
}

#[derive(Debug, Clone)]
pub struct MilestoneInput {
    pub name: String,
    pub domain: String,
    pub target_value: Option<f64>,
    pub target_unit: Option<String>,
    pub deadline: Option<Date>,
    pub note: Option<String>,
}

impl MilestoneInput {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            domain: "weight".to_string(),
            target_value: None,
            target_unit: None,
            deadline: None,
            note: None,
        }
    }
    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = domain.into();
        self
    }
    pub fn target(mut self, value: f64, unit: impl Into<String>) -> Self {
        self.target_value = Some(value);
        self.target_unit = Some(unit.into());
        self
    }
    pub fn target_value(mut self, value: Option<f64>) -> Self {
        self.target_value = value;
        self
    }
    pub fn target_unit(mut self, unit: Option<String>) -> Self {
        self.target_unit = unit;
        self
    }
    pub fn deadline(mut self, deadline: Option<Date>) -> Self {
        self.deadline = deadline;
        self
    }
    pub fn note(mut self, note: Option<String>) -> Self {
        self.note = note;
        self
    }
}

/// Partial update: `None` leaves a field untouched; `Some(None)` clears an
/// optional field.
#[derive(Debug, Clone, Default)]
pub struct MilestoneUpdate {
    pub name: Option<String>,
    pub domain: Option<String>,
    pub target_value: Option<Option<f64>>,
    pub target_unit: Option<Option<String>>,
    pub deadline: Option<Option<Date>>,
    pub status: Option<String>,
    pub note: Option<Option<String>>,
}

fn validate_status(status: &str) -> CoreResult<()> {
    if MILESTONE_STATUSES.contains(&status) {
        Ok(())
    } else {
        Err(CoreError::Validation(format!(
            "unknown milestone status '{status}'"
        )))
    }
}

pub async fn create_milestone(conn: &mut Conn, input: &MilestoneInput) -> CoreResult<Milestone> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO milestones \
             (domain, name, target_value, target_unit, deadline, status, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                input.domain.clone().into(),
                input.name.clone().into(),
                input.target_value.into(),
                input.target_unit.clone().into(),
                input.deadline.into(),
                "active".into(),
                input.note.clone().into(),
                now.into(),
                now.into(),
            ],
        )
        .await?;
    get_milestone(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("created milestone disappeared".to_string()))
}

pub async fn get_milestone(conn: &mut Conn, milestone_id: i64) -> CoreResult<Option<Milestone>> {
    let row = conn
        .query_one(
            "SELECT * FROM milestones WHERE id = ?",
            params![milestone_id],
        )
        .await?;
    row.as_ref().map(Milestone::from_row).transpose()
}

pub async fn list_milestones(conn: &mut Conn, status: Option<&str>) -> CoreResult<Vec<Milestone>> {
    let mut sql = String::from("SELECT * FROM milestones");
    let mut bind = Vec::new();
    if let Some(status) = status {
        sql.push_str(" WHERE status = ?");
        bind.push(status.into());
    }
    sql.push_str(" ORDER BY CASE WHEN deadline IS NULL THEN 1 ELSE 0 END, deadline, id");
    let rows = conn.query_all(&sql, bind).await?;
    rows.iter().map(Milestone::from_row).collect()
}

pub async fn set_status(
    conn: &mut Conn,
    milestone_id: i64,
    status: &str,
) -> CoreResult<Option<Milestone>> {
    validate_status(status)?;
    let now = db_now();
    let updated = conn
        .execute(
            "UPDATE milestones SET status = ?, updated_at = ? WHERE id = ?",
            params![status, now, milestone_id],
        )
        .await?;
    if updated == 0 {
        return Ok(None);
    }
    get_milestone(conn, milestone_id).await
}

pub async fn update_milestone(
    conn: &mut Conn,
    milestone_id: i64,
    update: &MilestoneUpdate,
) -> CoreResult<Option<Milestone>> {
    let Some(mut row) = get_milestone(conn, milestone_id).await? else {
        return Ok(None);
    };
    if let Some(status) = update.status.as_deref() {
        validate_status(status)?;
        row.status = status.to_string();
    }
    if let Some(name) = update.name.as_deref() {
        row.name = name.to_string();
    }
    if let Some(domain) = update.domain.as_deref() {
        row.domain = domain.to_string();
    }
    if let Some(value) = update.target_value {
        row.target_value = value;
    }
    if let Some(unit) = &update.target_unit {
        row.target_unit = unit.clone();
    }
    if let Some(deadline) = update.deadline {
        row.deadline = deadline;
    }
    if let Some(note) = &update.note {
        row.note = note.clone();
    }
    let now = db_now();
    conn.execute(
        "UPDATE milestones SET name = ?, domain = ?, target_value = ?, target_unit = ?, \
         deadline = ?, status = ?, note = ?, updated_at = ? WHERE id = ?",
        vec![
            row.name.clone().into(),
            row.domain.clone().into(),
            row.target_value.into(),
            row.target_unit.clone().into(),
            row.deadline.into(),
            row.status.clone().into(),
            row.note.clone().into(),
            now.into(),
            milestone_id.into(),
        ],
    )
    .await?;
    row.updated_at = Some(now);
    Ok(Some(row))
}

pub async fn delete_milestone(conn: &mut Conn, milestone_id: i64) -> CoreResult<bool> {
    let deleted = conn
        .execute("DELETE FROM milestones WHERE id = ?", params![milestone_id])
        .await?;
    Ok(deleted > 0)
}

/// Latest active body-fat reading as `(percent, measured_on, source)`, where
/// source is `"bia"` (InBody/BIA scan) or `"navy"` (tape-formula estimate).
pub async fn current_body_fat(conn: &mut Conn) -> CoreResult<Option<(f64, Date, &'static str)>> {
    let source_pref = weight_service::body_fat_source_setting();
    let enabled = modules_service::get_enabled_modules(conn, None).await;
    let body_comp_enabled = enabled.get("body_comp").copied().unwrap_or(false);

    let mut navy: Option<(f64, Date)> = None;
    if source_pref == "latest" || source_pref == "navy" {
        let measurements = weight_service::list_body_measurements(conn).await?;
        for m in measurements.iter().rev() {
            if let Some(pct) = m.body_fat_pct {
                navy = Some((pct, m.date));
                break;
            }
        }
    }

    let mut bia: Option<(f64, Date)> = None;
    if body_comp_enabled && (source_pref == "latest" || source_pref == "bia") {
        let scans = body_scan_service::list_scans(conn, None, None).await?;
        for s in scans {
            let values: Vec<Value> = s
                .metrics
                .iter()
                .map(|m| {
                    json!({
                        "metric_key": m.metric_key,
                        "value": m.value,
                        "segment": m.segment,
                    })
                })
                .collect();
            if let Some(bf) = vitals_core::body_metrics::body_fat_pct_from_scan(&values) {
                bia = Some((bf, s.date));
                break;
            }
        }
    }

    if source_pref == "navy" {
        return Ok(navy.map(|(p, d)| (p, d, "navy")));
    }
    if source_pref == "bia" {
        return Ok(bia.map(|(p, d)| (p, d, "bia")));
    }
    if let Some((p, d)) = bia {
        return Ok(Some((p, d, "bia")));
    }
    Ok(navy.map(|(p, d)| (p, d, "navy")))
}

const WEIGHT_UNITS: &[&str] = &["kg", "кг"];
const PERCENT_UNITS: &[&str] = &["%", "pct", "percent", "процент", "проценты"];

/// Guard against a goal whose `target_unit` doesn't match what `progress()`
/// actually measures for its domain.
pub fn unit_matches_domain(domain: &str, target_unit: Option<&str>) -> bool {
    let Some(unit) = target_unit.filter(|u| !u.is_empty()) else {
        return true;
    };
    let normalized = unit.trim().to_lowercase();
    if domain == "weight" {
        return WEIGHT_UNITS.contains(&normalized.as_str());
    }
    if domain == "body_comp" {
        return PERCENT_UNITS.contains(&normalized.as_str());
    }
    true
}

/// The target of the first active weight goal, or `None` when no weight goal
/// is open.
pub async fn active_weight_target_kg(conn: &mut Conn) -> CoreResult<Option<f64>> {
    for m in list_milestones(conn, Some("active")).await? {
        if m.domain == "weight"
            && m.target_value.is_some()
            && unit_matches_domain(&m.domain, m.target_unit.as_deref())
        {
            return Ok(m.target_value);
        }
    }
    Ok(None)
}

/// Distance covered from `start` toward `target` as 0–100%, or `None` when
/// `start <= target` or any bound is missing.
pub fn weight_goal_pct(
    start: Option<f64>,
    current: Option<f64>,
    target: Option<f64>,
) -> Option<i64> {
    let (Some(start), Some(current), Some(target)) = (start, current, target) else {
        return None;
    };
    if start <= target {
        return None;
    }
    let total = start - target;
    let done = (start - current).max(0.0);
    let pct = (done / total * 100.0).round_ties_even() as i64;
    Some(pct.clamp(0, 100))
}

/// Live progress for a goal. Weight goals get current/remaining/pct vs target;
/// others just echo status + days-to-deadline.
///
/// This function is read-only — it never mutates the DB. Callers that want to
/// auto-close achieved goals after a write should call [`reconcile_achieved`].
pub async fn progress(conn: &mut Conn, milestone: &mut Milestone) -> CoreResult<Value> {
    let weights = if milestone.domain == "weight" && milestone.target_value.is_some() {
        Some(weight_service::list_active_weights(conn, None, None).await?)
    } else {
        None
    };
    let bf = if milestone.domain == "body_comp" && milestone.target_value.is_some() {
        Some(current_body_fat(conn).await?)
    } else {
        None
    };
    let bf_method = weight_service::body_fat_source_setting();
    let weights_pair = weights
        .as_ref()
        .and_then(|rows| Some((rows.first()?.weight_kg, rows.last()?.weight_kg)));
    let bf_reading = bf.flatten();
    Ok(compute_progress_card(
        milestone,
        weights_pair,
        bf_reading,
        &bf_method,
    ))
}

fn compute_progress_card(
    milestone: &Milestone,
    weights_pair: Option<(f64, f64)>,
    bf_reading: Option<(f64, Date, &'static str)>,
    bf_method: &str,
) -> Value {
    let today = today_local();
    let days_left = milestone
        .deadline
        .map(|d| i64::from((d - today).get_days()));

    let mut out = json!({
        "id": milestone.id,
        "name": milestone.name,
        "domain": milestone.domain,
        "status": milestone.status,
        "target_value": milestone.target_value,
        "target_unit": milestone.target_unit,
        "deadline": milestone.deadline.map(util::date_str),
        "days_left": days_left,
        "current": Value::Null,
        "remaining": Value::Null,
        "pct": Value::Null,
    });

    let unit_ok = unit_matches_domain(&milestone.domain, milestone.target_unit.as_deref());
    if milestone.domain == "weight" && milestone.target_value.is_some() && unit_ok {
        if let Some((start, current)) = weights_pair {
            let target = milestone.target_value.unwrap_or(0.0);
            let rem = util::round_to(current - target, 2);
            out["current"] = json!(util::round_to(current, 2));
            out["remaining"] = json!(rem);
            out["pct"] = json!(weight_goal_pct(Some(start), Some(current), Some(target)));
        }
    } else if milestone.domain == "body_comp" && milestone.target_value.is_some() && unit_ok {
        out["method"] = json!(if bf_method.is_empty() {
            "latest".to_string()
        } else {
            bf_method.to_string()
        });
        out["as_of"] = Value::Null;
        out["source"] = Value::Null;
        if let Some((current, as_of, source)) = bf_reading {
            let target = milestone.target_value.unwrap_or(0.0);
            let rem = util::round_to(current - target, 2);
            out["current"] = json!(util::round_to(current, 2));
            out["remaining"] = json!(rem);
            out["as_of"] = json!(util::date_str(as_of));
            out["source"] = json!(source);
        }
    }

    if milestone.status != "active" {
        if let Some(updated_at) = milestone.updated_at {
            let closed_on = updated_at.date();
            out["closed_on"] = json!(util::date_str(closed_on));
            if let Some(deadline) = milestone.deadline {
                out["deadline_margin_days"] = json!(i64::from((deadline - closed_on).get_days()));
            }
        }
    }
    out
}

/// Check whether a goal's current value has crossed its target, guarding gain
/// goals (`start < target`) from being immediately marked achieved while still
/// below target.
fn is_goal_reached(domain: &str, start: Option<f64>, current: f64, target: f64) -> bool {
    if domain == "weight" {
        if let Some(s) = start {
            if s < target {
                return current >= target;
            }
            if s > target {
                return current <= target;
            }
        }
        return false;
    }
    current <= target
}

/// Close any active weight or body-composition goal whose target has been
/// reached. Intended to run on write paths (e.g. after logging weight/scan).
pub async fn reconcile_achieved(conn: &mut Conn) -> CoreResult<Vec<i64>> {
    let mut rows = list_milestones(conn, Some("active")).await?;
    let need_weight = rows.iter().any(|m| {
        m.domain == "weight"
            && m.target_value.is_some()
            && unit_matches_domain(&m.domain, m.target_unit.as_deref())
    });
    let need_bf = rows.iter().any(|m| {
        m.domain == "body_comp"
            && m.target_value.is_some()
            && unit_matches_domain(&m.domain, m.target_unit.as_deref())
    });
    let weights_pair = if need_weight {
        let weights = weight_service::list_active_weights(conn, None, None).await?;
        weights
            .first()
            .zip(weights.last())
            .map(|(f, l)| (f.weight_kg, l.weight_kg))
    } else {
        None
    };
    let bf_reading = if need_bf {
        current_body_fat(conn).await?
    } else {
        None
    };
    let now = db_now();
    let mut closed = Vec::new();
    for m in &mut rows {
        let Some(target) = m.target_value else {
            continue;
        };
        if !unit_matches_domain(&m.domain, m.target_unit.as_deref()) {
            continue;
        }
        let reached = match m.domain.as_str() {
            "weight" => weights_pair.is_some_and(|(start, current)| {
                is_goal_reached("weight", Some(start), current, target)
            }),
            "body_comp" => bf_reading
                .is_some_and(|(current, _, _)| is_goal_reached("body_comp", None, current, target)),
            _ => false,
        };
        if reached {
            conn.execute(
                "UPDATE milestones SET status = ?, updated_at = ? WHERE id = ?",
                params!["achieved", now, m.id],
            )
            .await?;
            m.status = "achieved".to_string();
            m.updated_at = Some(now);
            closed.push(m.id);
        }
    }
    Ok(closed)
}

/// All goals with progress computed — loads weight and body-fat readings once.
/// Does not mutate DB state.
pub async fn dashboard_cards(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let rows = list_milestones(conn, None).await?;
    let need_weight = rows.iter().any(|m| {
        m.domain == "weight"
            && m.target_value.is_some()
            && unit_matches_domain(&m.domain, m.target_unit.as_deref())
    });
    let need_bf = rows.iter().any(|m| {
        m.domain == "body_comp"
            && m.target_value.is_some()
            && unit_matches_domain(&m.domain, m.target_unit.as_deref())
    });
    let weights_pair = if need_weight {
        let weights = weight_service::list_active_weights(conn, None, None).await?;
        weights
            .first()
            .zip(weights.last())
            .map(|(f, l)| (f.weight_kg, l.weight_kg))
    } else {
        None
    };
    let bf_reading = if need_bf {
        current_body_fat(conn).await?
    } else {
        None
    };
    let bf_method = if need_bf {
        weight_service::body_fat_source_setting()
    } else {
        String::new()
    };
    let mut cards = Vec::with_capacity(rows.len());
    for row in &rows {
        cards.push(compute_progress_card(
            row,
            weights_pair,
            bf_reading,
            &bf_method,
        ));
    }
    Ok(cards)
}
