//! What the owner planned to do next, and when: "book the follow-up
//! after the check-up", "new running shoes on the 3rd".
//!
//! A step has a date and may wait for another step. It is *due* once its date
//! has come and the step it waits for is closed. Closing a step records that it
//! happened; it never changes the catalog or the protocol it talks about.

use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::enums::DOMAINS;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::params;
use vitals_core::timeutils::{db_now, format_date, now_local};

pub const STATUS_OPEN: &str = "open";
pub const STATUS_DONE: &str = "done";
pub const STATUS_CANCELLED: &str = "cancelled";
pub const STATUSES: &[&str] = &[STATUS_OPEN, STATUS_DONE, STATUS_CANCELLED];
pub const TITLE_MAX: usize = 200;
/// How far ahead the Today screen looks.
pub const AGENDA_DAYS: i64 = 14;
pub const POSTPONE_MAX_DAYS: i64 = 365;

#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub id: i64,
    pub date: Date,
    pub remind_at: Option<String>,
    pub domain: String,
    pub source: String,
    pub title: String,
    pub note: Option<String>,
    pub status: String,
    pub after_step_id: Option<i64>,
    /// Local time: the day a step was closed is the owner's day, not UTC's.
    pub closed_at: Option<DateTime>,
}

impl PlanStep {
    fn from_row(row: &DbRow) -> CoreResult<Self> {
        let missing = |column: &str| CoreError::Db(format!("plan_steps row missing {column}"));
        Ok(Self {
            id: row.int("id").ok_or_else(|| missing("id"))?,
            date: row.date("date").ok_or_else(|| missing("date"))?,
            remind_at: row.opt_str("remind_at"),
            domain: row.str("domain").ok_or_else(|| missing("domain"))?,
            source: row.str("source").ok_or_else(|| missing("source"))?,
            title: row.str("title").ok_or_else(|| missing("title"))?,
            note: row.opt_str("note"),
            status: row.str("status").ok_or_else(|| missing("status"))?,
            after_step_id: row.opt_int("after_step_id"),
            closed_at: row.opt_datetime("closed_at"),
        })
    }

    pub fn is_open(&self) -> bool {
        self.status == STATUS_OPEN
    }
}

/// The editable fields of a step, as a whole.
#[derive(Debug, Clone, PartialEq)]
pub struct StepInput {
    pub title: String,
    pub date: Date,
    pub remind_at: Option<String>,
    pub domain: String,
    pub note: Option<String>,
    pub after_step_id: Option<i64>,
}

impl StepInput {
    pub fn new(title: impl Into<String>, date: Date) -> Self {
        Self {
            title: title.into(),
            date,
            remind_at: None,
            domain: "timeline".to_string(),
            note: None,
            after_step_id: None,
        }
    }

    pub fn from_step(step: &PlanStep) -> Self {
        Self {
            title: step.title.clone(),
            date: step.date,
            remind_at: step.remind_at.clone(),
            domain: step.domain.clone(),
            note: step.note.clone(),
            after_step_id: step.after_step_id,
        }
    }
}

fn is_hhmm(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && text[..2].parse::<u8>().is_ok_and(|h| h < 24)
        && text[3..].parse::<u8>().is_ok_and(|m| m < 60)
}

/// Trim and check the fields; `id` is the step being edited, if any.
async fn validated(conn: &mut Conn, input: &StepInput, id: Option<i64>) -> CoreResult<StepInput> {
    let text = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let mut out = input.clone();
    out.title = input.title.trim().to_string();
    out.note = text(&input.note);
    out.remind_at = text(&input.remind_at);
    if out.title.is_empty() {
        return Err(CoreError::Validation("title is required".to_string()));
    }
    if out.title.chars().count() > TITLE_MAX {
        return Err(CoreError::Validation(format!(
            "title is longer than {TITLE_MAX} characters"
        )));
    }
    if !DOMAINS.contains(&out.domain.as_str()) {
        return Err(CoreError::Validation(format!(
            "domain must be one of: {}",
            DOMAINS.join(", ")
        )));
    }
    if let Some(at) = out.remind_at.as_deref() {
        if !at.is_ascii() || !is_hhmm(at) {
            return Err(CoreError::Validation("remind_at must be HH:MM".to_string()));
        }
    }
    // Follow the chain up: it must exist and must not lead back to this step.
    let mut next = out.after_step_id;
    let mut seen: HashSet<i64> = id.into_iter().collect();
    let mut first = true;
    while let Some(step_id) = next {
        if !seen.insert(step_id) {
            return Err(CoreError::Validation(
                "a step cannot wait for itself".to_string(),
            ));
        }
        next = match get_step(conn, step_id).await? {
            Some(step) => step.after_step_id,
            None if first => {
                return Err(CoreError::Validation(format!(
                    "step {step_id} to wait for was not found"
                )))
            }
            None => None,
        };
        first = false;
    }
    Ok(out)
}

pub async fn create_step(conn: &mut Conn, input: &StepInput, source: &str) -> CoreResult<PlanStep> {
    let input = validated(conn, input, None).await?;
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO plan_steps (title, note, remind_at, status, after_step_id, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![input.title, input.note, input.remind_at, STATUS_OPEN, input.after_step_id, input.date, input.domain, source, now, now],
        )
        .await?;
    require_step(conn, id).await
}

/// Replace every editable field. `None` when the step is missing.
pub async fn update_step(
    conn: &mut Conn,
    step_id: i64,
    input: &StepInput,
) -> CoreResult<Option<PlanStep>> {
    if get_step(conn, step_id).await?.is_none() {
        return Ok(None);
    }
    let input = validated(conn, input, Some(step_id)).await?;
    conn.execute(
        "UPDATE plan_steps SET title = ?, note = ?, remind_at = ?, after_step_id = ?, date = ?, domain = ?, updated_at = ? WHERE id = ?",
        params![input.title, input.note, input.remind_at, input.after_step_id, input.date, input.domain, db_now(), step_id],
    )
    .await?;
    get_step(conn, step_id).await
}

/// Close or reopen a step. Setting the status it already has changes nothing.
pub async fn set_status(
    conn: &mut Conn,
    step_id: i64,
    status: &str,
) -> CoreResult<Option<PlanStep>> {
    if !STATUSES.contains(&status) {
        return Err(CoreError::Validation(format!(
            "status must be one of: {}",
            STATUSES.join(", ")
        )));
    }
    let Some(step) = get_step(conn, step_id).await? else {
        return Ok(None);
    };
    if step.status == status {
        return Ok(Some(step));
    }
    let closed_at = (status != STATUS_OPEN).then(now_local);
    conn.execute(
        "UPDATE plan_steps SET status = ?, closed_at = ?, updated_at = ? WHERE id = ?",
        params![status, closed_at, db_now(), step_id],
    )
    .await?;
    get_step(conn, step_id).await
}

/// Move an open step to `days` after today, or after its own date when that is
/// still ahead. `None` when the step is missing or already closed.
pub async fn postpone(
    conn: &mut Conn,
    step_id: i64,
    days: i64,
    today: Date,
) -> CoreResult<Option<PlanStep>> {
    if !(1..=POSTPONE_MAX_DAYS).contains(&days) {
        return Err(CoreError::Validation(format!(
            "days must be between 1 and {POSTPONE_MAX_DAYS}"
        )));
    }
    let Some(step) = get_step(conn, step_id).await?.filter(PlanStep::is_open) else {
        return Ok(None);
    };
    let date = step
        .date
        .max(today)
        .checked_add(days.days())
        .map_err(|e| CoreError::Validation(format!("date out of range: {e}")))?;
    conn.execute(
        "UPDATE plan_steps SET date = ?, updated_at = ? WHERE id = ?",
        params![date, db_now(), step_id],
    )
    .await?;
    get_step(conn, step_id).await
}

/// Delete a step; the ones that waited for it stop waiting.
pub async fn delete_step(conn: &mut Conn, step_id: i64) -> CoreResult<bool> {
    conn.execute(
        "UPDATE plan_steps SET after_step_id = NULL, updated_at = ? WHERE after_step_id = ?",
        params![db_now(), step_id],
    )
    .await?;
    let deleted = conn
        .execute("DELETE FROM plan_steps WHERE id = ?", params![step_id])
        .await?;
    Ok(deleted > 0)
}

pub async fn get_step(conn: &mut Conn, step_id: i64) -> CoreResult<Option<PlanStep>> {
    let row = conn
        .query_one("SELECT * FROM plan_steps WHERE id = ?", params![step_id])
        .await?;
    row.as_ref().map(PlanStep::from_row).transpose()
}

async fn require_step(conn: &mut Conn, step_id: i64) -> CoreResult<PlanStep> {
    get_step(conn, step_id)
        .await?
        .ok_or_else(|| CoreError::Internal(format!("plan step {step_id} disappeared")))
}

/// Steps by date, soonest first, optionally of one status.
pub async fn list_steps(conn: &mut Conn, status: Option<&str>) -> CoreResult<Vec<PlanStep>> {
    let rows = match status {
        Some(status) => {
            conn.query_all(
                "SELECT * FROM plan_steps WHERE status = ? ORDER BY date, id",
                params![status],
            )
            .await?
        }
        None => {
            conn.query_all("SELECT * FROM plan_steps ORDER BY date, id", vec![])
                .await?
        }
    };
    rows.iter().map(PlanStep::from_row).collect()
}

/// A step together with the one it waits for.
#[derive(Debug, Clone, PartialEq)]
pub struct StepView {
    pub step: PlanStep,
    pub after: Option<PlanStep>,
}

impl StepView {
    /// The open step this one is waiting for.
    pub fn waiting_for(&self) -> Option<&PlanStep> {
        self.after.as_ref().filter(|step| step.is_open())
    }

    /// The first day the step can be done: its date, or the day the step before
    /// it was closed if that came later. `None` while it waits.
    pub fn actionable_from(&self) -> Option<Date> {
        if self.waiting_for().is_some() {
            return None;
        }
        let unblocked = self
            .after
            .as_ref()
            .and_then(|step| step.closed_at)
            .map(|at| at.date());
        Some(unblocked.map_or(self.step.date, |day| day.max(self.step.date)))
    }

    pub fn is_due(&self, today: Date) -> bool {
        self.step.is_open() && self.actionable_from().is_some_and(|day| day <= today)
    }

    pub fn to_json(&self, today: Date) -> Value {
        let step = &self.step;
        json!({
            "id": step.id,
            "date": format_date(step.date),
            "remind_at": step.remind_at,
            "domain": step.domain,
            "title": step.title,
            "note": step.note,
            "status": step.status,
            "after_step_id": step.after_step_id,
            "waiting_for": self.waiting_for().map(|s| s.title.clone()),
            "due": self.is_due(today),
            "days_left": i64::from((step.date - today).get_days()),
            "closed_on": step.closed_at.map(|at| format_date(at.date())),
        })
    }
}

pub async fn list_views(conn: &mut Conn, status: Option<&str>) -> CoreResult<Vec<StepView>> {
    let all = list_steps(conn, None).await?;
    let by_id: HashMap<i64, PlanStep> = all.iter().map(|s| (s.id, s.clone())).collect();
    Ok(all
        .into_iter()
        .filter(|step| status.is_none_or(|status| step.status == status))
        .map(|step| StepView {
            after: step.after_step_id.and_then(|id| by_id.get(&id).cloned()),
            step,
        })
        .collect())
}

pub async fn get_view(conn: &mut Conn, step_id: i64) -> CoreResult<Option<StepView>> {
    let Some(step) = get_step(conn, step_id).await? else {
        return Ok(None);
    };
    let after = match step.after_step_id {
        Some(id) => get_step(conn, id).await?,
        None => None,
    };
    Ok(Some(StepView { step, after }))
}

/// Open steps that are due or come up within [`AGENDA_DAYS`].
pub async fn agenda(conn: &mut Conn, today: Date) -> CoreResult<Vec<StepView>> {
    let horizon = today + AGENDA_DAYS.days();
    Ok(list_views(conn, Some(STATUS_OPEN))
        .await?
        .into_iter()
        .filter(|view| view.step.date <= horizon)
        .collect())
}
