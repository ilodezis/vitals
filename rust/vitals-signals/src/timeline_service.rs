//! Timeline service — the cross-domain event feed + per-domain chart overlays.
//!
//! Ported from `vitals/services/timeline_service.py`. Two kinds of events feed
//! the `/timeline` page:
//! * **manual** `annotations` rows the owner drops (trip, illness, protocol
//!   change, a free-form note);
//! * **derived** events read live from other domains' own rows — never
//!   duplicated into `annotations`.
//!
//! `overlays_for` only surfaces manual flags (plus optionally supplement
//! start/stop markers) on a domain chart; derived noise/phase bands are already
//! first-class series in their own domain.

use std::collections::{BTreeSet, HashMap};

use jiff::civil::{Date, DateTime};
use serde_json::{json, Value};
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::ANNOTATION_KINDS;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n::t;
use vitals_core::params;
use vitals_core::timeutils::{db_now, format_date, today_local};

pub const DOMAIN: &str = "timeline";

pub const GLP1_DOMAIN: &str = "glp1";
pub const LABS_DOMAIN: &str = "labs";
pub const MEDICAL_DOMAIN: &str = "medical";
pub const BODY_DOMAIN: &str = "body_comp";
pub const WEIGHT_DOMAIN: &str = "weight";
pub const SKINCARE_DOMAIN: &str = "skincare";
pub const SUPP_DOMAIN: &str = "supplements";
pub const GENETICS_DOMAIN: &str = "genetics";

/// Tone for a manual annotation, by kind — an illness/travel flag reads as a
/// mild warning, a protocol change/life event/note carry no tone at all.
pub fn tone_for_kind(kind: &str) -> &'static str {
    match kind {
        "illness" | "travel" => "warn",
        _ => "",
    }
}

fn t_replace(key: &str, pairs: &[(&str, String)]) -> String {
    let mut text = t(key, &[]);
    for (name, value) in pairs {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

/// Python's `format(value, "g")` for the dose label in the timeline title.
fn format_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let abs = value.abs();
    let sci = format!("{:.5e}", abs);
    let Some((mantissa, exp_str)) = sci.split_once('e') else {
        return format!("{value}");
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let trimmed = digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };

    if !(-4..6).contains(&exp) {
        let mut m = digits.to_string();
        if m.len() > 1 {
            m.insert(1, '.');
        }
        let exp_sign = if exp < 0 { "-" } else { "+" };
        return format!("{sign}{m}e{exp_sign}{:02}", exp.abs());
    }

    let mut out = String::new();
    if exp >= 0 {
        let pos = (exp + 1) as usize;
        if pos >= digits.len() {
            out.push_str(digits);
            out.push_str(&"0".repeat(pos - digits.len()));
        } else {
            out.push_str(&digits[..pos]);
            out.push('.');
            out.push_str(&digits[pos..]);
        }
    } else {
        out.push_str("0.");
        out.push_str(&"0".repeat((-exp - 1) as usize));
        out.push_str(digits);
    }
    format!("{sign}{out}")
}

fn required_str(row: &DbRow, column: &str) -> CoreResult<String> {
    row.str(column)
        .ok_or_else(|| CoreError::Db(format!("row missing {column}")))
}

fn required_date(row: &DbRow, column: &str) -> CoreResult<Date> {
    row.date(column)
        .ok_or_else(|| CoreError::Db(format!("row missing {column}")))
}

fn required_datetime(row: &DbRow, column: &str) -> CoreResult<DateTime> {
    row.datetime(column)
        .ok_or_else(|| CoreError::Db(format!("row missing {column}")))
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineEvent {
    pub date: Date,
    pub end_date: Option<Date>,
    pub domain: String,
    pub kind: String,
    pub title: String,
    pub detail: Option<String>,
    pub tone: String,
    pub source: String,
    pub ref_: String,
}

impl TimelineEvent {
    pub fn to_dict(&self) -> Value {
        json!({
            "date": format_date(self.date),
            "end_date": self.end_date.map(format_date),
            "domain": self.domain,
            "kind": self.kind,
            "title": self.title,
            "detail": self.detail,
            "tone": self.tone,
            "source": self.source,
            "ref": self.ref_,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Annotation {
    pub id: i64,
    pub date: Date,
    pub end_date: Option<Date>,
    pub domain: String,
    pub source: String,
    pub kind: String,
    pub title: String,
    pub note: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

fn annotation_from_row(row: &DbRow) -> CoreResult<Annotation> {
    Ok(Annotation {
        id: row
            .int("id")
            .ok_or_else(|| CoreError::Db("annotations row missing id".to_string()))?,
        date: required_date(row, "date")?,
        end_date: row.opt_date("end_date"),
        domain: required_str(row, "domain")?,
        source: required_str(row, "source")?,
        kind: required_str(row, "kind")?,
        title: required_str(row, "title")?,
        note: row.opt_str("note"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

// ── Manual annotations (CRUD) ─────────────────────────────────────────────────

/// Create a manual annotation. `kind` must be one of [`ANNOTATION_KINDS`];
/// `end_date`, when present, must not precede `on_date`. `domain` is the chart
/// scope (`timeline` = global).
pub async fn create_annotation(
    conn: &mut Conn,
    title: &str,
    on_date: Date,
    end_date: Option<Date>,
    kind: &str,
    domain: &str,
    note: Option<&str>,
) -> CoreResult<Annotation> {
    validate_annotation(title, on_date, end_date, kind, "title is required")?;
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO annotations (end_date, kind, title, note, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![end_date, kind, title, note, on_date, domain, "manual", now, now],
        )
        .await?;
    Ok(Annotation {
        id,
        date: on_date,
        end_date,
        domain: domain.to_string(),
        source: "manual".to_string(),
        kind: kind.to_string(),
        title: title.to_string(),
        note: note.map(|n| n.to_string()),
        created_at: Some(now),
        updated_at: Some(now),
    })
}

/// Replace every editable field of an annotation. `None` when the row is missing.
#[allow(clippy::too_many_arguments)]
pub async fn update_annotation(
    conn: &mut Conn,
    annotation_id: i64,
    title: &str,
    on_date: Date,
    end_date: Option<Date>,
    kind: &str,
    domain: &str,
    note: Option<&str>,
) -> CoreResult<Option<Annotation>> {
    let Some(mut row) = get_annotation(conn, annotation_id).await? else {
        return Ok(None);
    };
    validate_annotation(title, on_date, end_date, kind, "title cannot be empty")?;
    let now = db_now();
    conn.execute(
        "UPDATE annotations SET title = ?, date = ?, end_date = ?, kind = ?, domain = ?, note = ?, updated_at = ? WHERE id = ?",
        params![title, on_date, end_date, kind, domain, note, now, annotation_id],
    )
    .await?;
    row.title = title.to_string();
    row.date = on_date;
    row.end_date = end_date;
    row.kind = kind.to_string();
    row.domain = domain.to_string();
    row.note = note.map(|n| n.to_string());
    row.updated_at = Some(now);
    Ok(Some(row))
}

fn validate_annotation(
    title: &str,
    on_date: Date,
    end_date: Option<Date>,
    kind: &str,
    empty_title_message: &str,
) -> CoreResult<()> {
    if title.trim().is_empty() {
        return Err(CoreError::Validation(empty_title_message.to_string()));
    }
    if !ANNOTATION_KINDS.contains(&kind) {
        return Err(CoreError::Validation(format!(
            "kind must be one of: {}",
            ANNOTATION_KINDS.join(", ")
        )));
    }
    if let Some(end) = end_date {
        if end < on_date {
            return Err(CoreError::Validation(
                "end_date cannot be before date".to_string(),
            ));
        }
    }
    Ok(())
}

pub async fn get_annotation(conn: &mut Conn, annotation_id: i64) -> CoreResult<Option<Annotation>> {
    let row = conn
        .query_one(
            "SELECT * FROM annotations WHERE id = ? LIMIT 1",
            params![annotation_id],
        )
        .await?;
    match row {
        Some(row) => Ok(Some(annotation_from_row(&row)?)),
        None => Ok(None),
    }
}

pub async fn delete_annotation(conn: &mut Conn, annotation_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM annotations WHERE id = ?",
            params![annotation_id],
        )
        .await?;
    Ok(affected > 0)
}

/// Annotations overlapping `[start, end]` (either bound optional). A point
/// annotation overlaps a range iff its `date` falls inside it; a ranged one
/// overlaps iff the two ranges intersect.
pub async fn list_annotations(
    conn: &mut Conn,
    domain: Option<&str>,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<Annotation>> {
    let mut sql = String::from("SELECT * FROM annotations WHERE 1 = 1");
    let mut params_out: Vec<SqlVal> = Vec::new();
    if let Some(domain) = domain {
        sql.push_str(" AND domain = ?");
        params_out.push(domain.into());
    }
    if let Some(start) = start {
        sql.push_str(" AND COALESCE(end_date, date) >= ?");
        params_out.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        params_out.push(end.into());
    }
    sql.push_str(" ORDER BY date DESC, id DESC");
    let rows = conn.query_all(&sql, params_out).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(annotation_from_row(&row)?);
    }
    Ok(out)
}

// ── Derived events ───────────────────────────────────────────────────────────

struct SwitchEvent {
    date: Date,
    started: bool,
    name: String,
    inferred: bool,
    period_id: i64,
}

/// Start/stop events inside `[start, end]`, oldest first — the supplement
/// catalog's period history re-shaped for the timeline.
async fn supplement_switch_events(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<SwitchEvent>> {
    let mut sql = String::from(
        "SELECT p.id, p.supplement_id, p.date, p.end_date, p.source, s.name \
         FROM supplement_periods p \
         JOIN supplements s ON s.id = p.supplement_id \
         WHERE 1 = 1",
    );
    let mut params_out: Vec<SqlVal> = Vec::new();
    match (start, end) {
        (Some(s), Some(e)) => {
            sql.push_str(
                " AND ((p.date >= ? AND p.date <= ?) OR (p.end_date IS NOT NULL AND p.end_date >= ? AND p.end_date <= ?))",
            );
            params_out.push(s.into());
            params_out.push(e.into());
            params_out.push(s.into());
            params_out.push(e.into());
        }
        (Some(s), None) => {
            sql.push_str(" AND (p.date >= ? OR (p.end_date IS NOT NULL AND p.end_date >= ?))");
            params_out.push(s.into());
            params_out.push(s.into());
        }
        (None, Some(e)) => {
            sql.push_str(" AND (p.date <= ? OR (p.end_date IS NOT NULL AND p.end_date <= ?))");
            params_out.push(e.into());
            params_out.push(e.into());
        }
        (None, None) => {}
    }
    sql.push_str(" ORDER BY p.date ASC, p.id ASC");

    let rows = conn.query_all(&sql, params_out).await?;
    let within = |day: Date| {
        start.map(|s| day >= s).unwrap_or(true) && end.map(|e| day <= e).unwrap_or(true)
    };
    let mut events = Vec::new();
    for row in rows {
        let Some(name) = row.str("name") else {
            continue;
        };
        let Some(period_id) = row.int("id") else {
            continue;
        };
        let Some(period_date) = row.date("date") else {
            continue;
        };
        let inferred = row.str("source").as_deref() == Some("inferred");
        if within(period_date) {
            events.push(SwitchEvent {
                date: period_date,
                started: true,
                name: name.clone(),
                inferred,
                period_id,
            });
        }
        if let Some(end_date) = row.date("end_date") {
            if within(end_date) {
                events.push(SwitchEvent {
                    date: end_date,
                    started: false,
                    name,
                    inferred: false,
                    period_id,
                });
            }
        }
    }
    events.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.name.cmp(&b.name)));
    Ok(events)
}

async fn derived_events(
    conn: &mut Conn,
    allowed: Option<&BTreeSet<String>>,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<TimelineEvent>> {
    let want = |domain: &str| allowed.map(|set| set.contains(domain)).unwrap_or(true);
    let mut events = Vec::new();

    // GLP-1 dose phase starts — a phase change, not every injection.
    if want(GLP1_DOMAIN) {
        let mut sql = String::from("SELECT * FROM glp1_dose_phases WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![GLP1_DOMAIN.into()];
        if let Some(start) = start {
            // The event is the start: a phase that merely ends in the window
            // would read as a switch to the dose being left.
            sql.push_str(" AND start_date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND start_date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("dose phase missing id".to_string()))?;
            let drug = required_str(&row, "drug")?;
            let dose_mg = row
                .float("dose_mg")
                .ok_or_else(|| CoreError::Db("dose phase missing dose_mg".to_string()))?;
            events.push(TimelineEvent {
                date: required_date(&row, "start_date")?,
                end_date: None,
                domain: GLP1_DOMAIN.to_string(),
                kind: "protocol_change".to_string(),
                title: t_replace(
                    "timeline.derived.dose_phase_start",
                    &[
                        ("drug", t(&format!("enum.drug.{drug}"), &[])),
                        ("dose:g", format_g(dose_mg)),
                    ],
                ),
                detail: None,
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!("dose_phase:{id}"),
            });
        }
    }

    // Side effects, severity >= 3 — mild reactions are too noisy.
    if want(GLP1_DOMAIN) {
        let mut sql =
            String::from("SELECT * FROM glp1_side_effects WHERE domain = ? AND severity >= 3");
        let mut p: Vec<SqlVal> = vec![GLP1_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("side effect missing id".to_string()))?;
            let severity = row
                .int("severity")
                .ok_or_else(|| CoreError::Db("side effect missing severity".to_string()))?;
            events.push(TimelineEvent {
                date: required_date(&row, "date")?,
                end_date: None,
                domain: GLP1_DOMAIN.to_string(),
                kind: "side_effect".to_string(),
                title: t_replace(
                    "timeline.derived.side_effect",
                    &[
                        ("type", required_str(&row, "effect_type")?),
                        ("severity", severity.to_string()),
                    ],
                ),
                detail: row.opt_str("note"),
                tone: if severity >= 4 { "bad" } else { "warn" }.to_string(),
                source: "derived".to_string(),
                ref_: format!("side_effect:{id}"),
            });
        }
    }

    // Lab draws — one event per collection date, tone follows the worst flag.
    if want(LABS_DOMAIN) {
        let mut date_filter = String::from("WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![LABS_DOMAIN.into()];
        if let Some(start) = start {
            date_filter.push_str(" AND date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            date_filter.push_str(" AND date <= ?");
            p.push(end.into());
        }
        let count_sql =
            format!("SELECT date, COUNT(*) AS cnt FROM lab_results {date_filter} GROUP BY date ORDER BY date");
        let mut days: Vec<(Date, i64)> = Vec::new();
        for row in conn.query_all(&count_sql, p.clone()).await? {
            let on_date = required_date(&row, "date")?;
            let count = row.int("cnt").unwrap_or(0);
            days.push((on_date, count));
        }

        let flagged_sql = format!(
            "SELECT date, marker, flag FROM lab_results {date_filter} \
             AND flag IS NOT NULL AND flag != 'normal' ORDER BY date, id"
        );
        let mut flagged_by_day: HashMap<Date, Vec<(String, String)>> = HashMap::new();
        for row in conn.query_all(&flagged_sql, p).await? {
            let on_date = required_date(&row, "date")?;
            let Some(flag) = row.opt_str("flag").filter(|f| f != "normal") else {
                continue;
            };
            flagged_by_day
                .entry(on_date)
                .or_default()
                .push((row.str("marker").unwrap_or_default(), flag));
        }

        for (on_date, total_count) in days {
            let flagged = flagged_by_day.remove(&on_date).unwrap_or_default();
            let critical = flagged
                .iter()
                .any(|(_, flag)| flag == "critical_low" || flag == "critical_high");
            let tone = if critical {
                "bad"
            } else if flagged.is_empty() {
                ""
            } else {
                "warn"
            };
            let detail = if flagged.is_empty() {
                None
            } else {
                Some(
                    flagged
                        .iter()
                        .map(|(marker, flag)| {
                            format!("{marker} ({})", t(&format!("enum.flag.{flag}"), &[]))
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            };
            events.push(TimelineEvent {
                date: on_date,
                end_date: None,
                domain: LABS_DOMAIN.to_string(),
                kind: "note".to_string(),
                title: t_replace(
                    "timeline.derived.labs_batch",
                    &[("n", total_count.to_string())],
                ),
                detail,
                tone: tone.to_string(),
                source: "derived".to_string(),
                ref_: format!("labs:{}", format_date(on_date)),
            });
        }
    }

    // Medical records — one event per document, the summary as its detail.
    if want(MEDICAL_DOMAIN) {
        let mut sql = String::from(
            "SELECT id, date, kind, title, summary FROM medical_records WHERE domain = ?",
        );
        let mut p: Vec<SqlVal> = vec![MEDICAL_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("medical record missing id".to_string()))?;
            let kind = required_str(&row, "kind")?;
            events.push(TimelineEvent {
                date: required_date(&row, "date")?,
                end_date: None,
                domain: MEDICAL_DOMAIN.to_string(),
                kind: "note".to_string(),
                title: t_replace(
                    "timeline.derived.medical_record",
                    &[
                        ("kind", t(&format!("enum.record_kind.{kind}"), &[])),
                        ("title", required_str(&row, "title")?),
                    ],
                ),
                detail: row.opt_str("summary"),
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!("medical_record:{id}"),
            });
        }
    }

    // BIA / InBody scans.
    if want(BODY_DOMAIN) {
        let mut sql = String::from("SELECT id, date, device FROM body_scans WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![BODY_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("body scan missing id".to_string()))?;
            let device = row
                .opt_str("device")
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| t("timeline.derived.device_unknown", &[]));
            events.push(TimelineEvent {
                date: required_date(&row, "date")?,
                end_date: None,
                domain: BODY_DOMAIN.to_string(),
                kind: "note".to_string(),
                title: t_replace("timeline.derived.body_scan", &[("device", device)]),
                detail: None,
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!("body_scan:{id}"),
            });
        }
    }

    // Progress photos — a checkpoint marker only; never an inline image.
    if want(WEIGHT_DOMAIN) {
        let mut sql = String::from("SELECT id, date, note FROM progress_photos WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![WEIGHT_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("progress photo missing id".to_string()))?;
            events.push(TimelineEvent {
                date: required_date(&row, "date")?,
                end_date: None,
                domain: WEIGHT_DOMAIN.to_string(),
                kind: "photo".to_string(),
                title: t("timeline.derived.progress_photo", &[]),
                detail: row.opt_str("note"),
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!("progress_photo:{id}"),
            });
        }
    }

    // Face photos — the same marker-only rule.
    if want(SKINCARE_DOMAIN) {
        let mut sql = String::from("SELECT id, date, note FROM skincare_photos WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![SKINCARE_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND date >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("skincare photo missing id".to_string()))?;
            events.push(TimelineEvent {
                date: required_date(&row, "date")?,
                end_date: None,
                domain: SKINCARE_DOMAIN.to_string(),
                kind: "photo".to_string(),
                title: t("timeline.derived.skincare_photo", &[]),
                detail: row.opt_str("note"),
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!("skincare_photo:{id}"),
            });
        }
    }

    // Milestones — created (any status) and the achieved/missed transition.
    {
        let mut sql = String::from("SELECT * FROM milestones WHERE 1 = 1");
        let mut p: Vec<SqlVal> = Vec::new();
        if let Some(allowed) = allowed {
            let list: Vec<&str> = allowed.iter().map(String::as_str).collect();
            let placeholders = vec!["?"; list.len()].join(", ");
            sql.push_str(&format!(" AND domain IN ({placeholders})"));
            for d in list {
                p.push(d.into());
            }
        }
        if let Some(start) = start {
            sql.push_str(
                " AND (DATE(created_at) >= ? OR (status IN ('achieved', 'missed') AND DATE(updated_at) >= ?))",
            );
            p.push(start.into());
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(
                " AND (DATE(created_at) <= ? OR (status IN ('achieved', 'missed') AND DATE(updated_at) <= ?))",
            );
            p.push(end.into());
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("milestone missing id".to_string()))?;
            let domain = required_str(&row, "domain")?;
            let name = required_str(&row, "name")?;
            let status = required_str(&row, "status")?;
            let created_date = required_datetime(&row, "created_at")?.date();
            if within_range(created_date, start, end) {
                events.push(TimelineEvent {
                    date: created_date,
                    end_date: None,
                    domain: domain.clone(),
                    kind: "milestone".to_string(),
                    title: t_replace(
                        "timeline.derived.milestone_created",
                        &[("name", name.clone())],
                    ),
                    detail: None,
                    tone: String::new(),
                    source: "derived".to_string(),
                    ref_: format!("milestone_created:{id}"),
                });
            }
            let resolved_date = required_datetime(&row, "updated_at")?.date();
            if status == "achieved" && within_range(resolved_date, start, end) {
                events.push(TimelineEvent {
                    date: resolved_date,
                    end_date: None,
                    domain,
                    kind: "milestone".to_string(),
                    title: t_replace("timeline.derived.milestone_achieved", &[("name", name)]),
                    detail: None,
                    tone: "good".to_string(),
                    source: "derived".to_string(),
                    ref_: format!("milestone_achieved:{id}"),
                });
            } else if status == "missed" && within_range(resolved_date, start, end) {
                events.push(TimelineEvent {
                    date: resolved_date,
                    end_date: None,
                    domain,
                    kind: "milestone".to_string(),
                    title: t_replace("timeline.derived.milestone_missed", &[("name", name)]),
                    detail: None,
                    tone: "bad".to_string(),
                    source: "derived".to_string(),
                    ref_: format!("milestone_missed:{id}"),
                });
            }
        }
    }

    // Noise markers (weight) — complete the "why" log even though the chart
    // already shades them.
    if want(WEIGHT_DOMAIN) {
        let mut sql = String::from("SELECT * FROM noise_markers WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![WEIGHT_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND COALESCE(end_date, start_date) >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND start_date <= ?");
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("noise marker missing id".to_string()))?;
            events.push(TimelineEvent {
                date: required_date(&row, "start_date")?,
                end_date: row.opt_date("end_date"),
                domain: WEIGHT_DOMAIN.to_string(),
                kind: "note".to_string(),
                title: t_replace(
                    "timeline.derived.noise_period",
                    &[("reason", required_str(&row, "reason")?)],
                ),
                detail: None,
                tone: "warn".to_string(),
                source: "derived".to_string(),
                ref_: format!("noise_marker:{id}"),
            });
        }
    }

    // Supplements — started/stopped from the catalog's period history.
    if want(SUPP_DOMAIN) {
        for ev in supplement_switch_events(conn, start, end).await? {
            events.push(TimelineEvent {
                date: ev.date,
                end_date: None,
                domain: SUPP_DOMAIN.to_string(),
                kind: "protocol_change".to_string(),
                title: t_replace(
                    if ev.started {
                        "timeline.derived.supplement_started"
                    } else {
                        "timeline.derived.supplement_stopped"
                    },
                    &[("name", ev.name)],
                ),
                detail: if ev.inferred {
                    Some(t("timeline.derived.supplement_inferred", &[]))
                } else {
                    None
                },
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!(
                    "supplement_{}:{}",
                    if ev.started { "started" } else { "stopped" },
                    ev.period_id
                ),
            });
        }
    }

    // Skincare products — added/removed from the active routine.
    if want(SKINCARE_DOMAIN) {
        let mut sql = String::from(
            "SELECT id, name, active, created_at, updated_at FROM skincare_products WHERE 1 = 1",
        );
        let mut p: Vec<SqlVal> = Vec::new();
        if let Some(start) = start {
            sql.push_str(" AND (DATE(created_at) >= ? OR (active = ? AND DATE(updated_at) >= ?))");
            p.push(start.into());
            p.push(false.into());
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND (DATE(created_at) <= ? OR (active = ? AND DATE(updated_at) <= ?))");
            p.push(end.into());
            p.push(false.into());
            p.push(end.into());
        }
        for row in conn.query_all(&sql, p).await? {
            let id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("skincare product missing id".to_string()))?;
            let name = required_str(&row, "name")?;
            let active = row.opt_bool("active").unwrap_or(false);
            let added = required_datetime(&row, "created_at")?.date();
            if within_range(added, start, end) {
                events.push(TimelineEvent {
                    date: added,
                    end_date: None,
                    domain: SKINCARE_DOMAIN.to_string(),
                    kind: "protocol_change".to_string(),
                    title: t_replace("timeline.derived.skincare_added", &[("name", name.clone())]),
                    detail: None,
                    tone: String::new(),
                    source: "derived".to_string(),
                    ref_: format!("skincare_added:{id}"),
                });
            }
            if !active {
                let removed = required_datetime(&row, "updated_at")?.date();
                if within_range(removed, start, end) {
                    events.push(TimelineEvent {
                        date: removed,
                        end_date: None,
                        domain: SKINCARE_DOMAIN.to_string(),
                        kind: "protocol_change".to_string(),
                        title: t_replace("timeline.derived.skincare_removed", &[("name", name)]),
                        detail: None,
                        tone: String::new(),
                        source: "derived".to_string(),
                        ref_: format!("skincare_removed:{id}"),
                    });
                }
            }
        }
    }

    // Genetics — one-off VCF/manual import, grouped by day in SQL.
    if want(GENETICS_DOMAIN) {
        let mut sql =
            String::from("SELECT DATE(created_at) AS day, COUNT(*) AS cnt FROM genetic_variants WHERE domain = ?");
        let mut p: Vec<SqlVal> = vec![GENETICS_DOMAIN.into()];
        if let Some(start) = start {
            sql.push_str(" AND DATE(created_at) >= ?");
            p.push(start.into());
        }
        if let Some(end) = end {
            sql.push_str(" AND DATE(created_at) <= ?");
            p.push(end.into());
        }
        sql.push_str(" GROUP BY DATE(created_at) ORDER BY day");
        for row in conn.query_all(&sql, p).await? {
            let day = required_date(&row, "day")?;
            let count = row.int("cnt").unwrap_or(0);
            events.push(TimelineEvent {
                date: day,
                end_date: None,
                domain: GENETICS_DOMAIN.to_string(),
                kind: "note".to_string(),
                title: t_replace(
                    "timeline.derived.genetics_import",
                    &[("n", count.to_string())],
                ),
                detail: None,
                tone: String::new(),
                source: "derived".to_string(),
                ref_: format!("genetics_import:{}", format_date(day)),
            });
        }
    }

    Ok(events)
}

fn within_range(day: Date, start: Option<Date>, end: Option<Date>) -> bool {
    start.map(|s| day >= s).unwrap_or(true) && end.map(|e| day <= e).unwrap_or(true)
}

/// The unified feed: manual annotations + derived events, newest first.
pub async fn list_events(
    conn: &mut Conn,
    domains: Option<&[String]>,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> CoreResult<Vec<TimelineEvent>> {
    if limit < 0 {
        return Err(CoreError::Validation(
            "limit must be non-negative".to_string(),
        ));
    }
    if limit == 0 {
        return Ok(Vec::new());
    }

    let allowed: Option<BTreeSet<String>> = domains.map(|list| {
        let mut set: BTreeSet<String> = list.iter().cloned().collect();
        set.insert(DOMAIN.to_string());
        set
    });

    let mut events = Vec::new();
    for annotation in list_annotations(conn, None, start, end).await? {
        if allowed
            .as_ref()
            .is_some_and(|set| !set.contains(&annotation.domain))
        {
            continue;
        }
        events.push(TimelineEvent {
            date: annotation.date,
            end_date: annotation.end_date,
            domain: annotation.domain,
            kind: annotation.kind.clone(),
            title: annotation.title,
            detail: annotation.note,
            tone: tone_for_kind(&annotation.kind).to_string(),
            source: "manual".to_string(),
            ref_: format!("annotation:{}", annotation.id),
        });
    }

    events.extend(derived_events(conn, allowed.as_ref(), start, end).await?);

    events.sort_by_key(|a| std::cmp::Reverse(a.date));
    events.truncate(limit as usize);
    Ok(events)
}

// ── Chart overlays ────────────────────────────────────────────────────────────

/// Manual-annotation overlays for one domain's chart: the domain's own flags
/// plus global ones (`Domain.TIMELINE`). Shape matches the existing noise/phase
/// overlay dicts (`{start, end?, label, tone, kind}`).
pub async fn overlays_for(
    conn: &mut Conn,
    domain: &str,
    start: Option<Date>,
    end: Option<Date>,
    with_supplements: bool,
) -> CoreResult<Vec<Value>> {
    let own = list_annotations(conn, Some(domain), start, end).await?;
    let mut annotations = own;
    if domain != DOMAIN {
        annotations.extend(list_annotations(conn, Some(DOMAIN), start, end).await?);
    }

    let mut overlays: Vec<Value> = annotations
        .into_iter()
        .map(|annotation| {
            json!({
                "start": format_date(annotation.date),
                "end": annotation.end_date.map(format_date),
                "label": annotation.title,
                "tone": tone_for_kind(&annotation.kind),
                "kind": annotation.kind,
            })
        })
        .collect();

    if with_supplements {
        for ev in supplement_switch_events(conn, start, end).await? {
            if ev.inferred {
                continue;
            }
            overlays.push(json!({
                "start": format_date(ev.date),
                "end": Value::Null,
                "label": t_replace(
                    if ev.started {
                        "timeline.derived.supplement_started"
                    } else {
                        "timeline.derived.supplement_stopped"
                    },
                    &[("name", ev.name)],
                ),
                "tone": "",
                "kind": "protocol_change",
            }));
        }
    }
    Ok(overlays)
}

// ── Full view collection for API / UI ─────────────────────────────────────────

/// Collect everything needed by the Timeline feed in one round-trip.
pub async fn collect(conn: &mut Conn, domain: Option<&str>, limit: i64) -> CoreResult<Value> {
    let domains_filter = domain
        .filter(|d| !d.is_empty() && *d != "all")
        .map(|d| vec![d.to_string()]);
    let events = list_events(conn, domains_filter.as_deref(), None, None, limit).await?;

    let mut event_dicts = Vec::with_capacity(events.len());
    let mut manual_count = 0usize;
    for event in &events {
        let mut dict = event.to_dict();
        let ann_id = if event.source == "manual" {
            event
                .ref_
                .strip_prefix("annotation:")
                .and_then(|raw| raw.parse::<i64>().ok())
        } else {
            None
        };
        if let Value::Object(map) = &mut dict {
            map.insert(
                "id".to_string(),
                ann_id.map(Value::from).unwrap_or(Value::Null),
            );
            map.insert("manual".to_string(), Value::Bool(event.source == "manual"));
            map.insert("dom".to_string(), Value::String(event.domain.clone()));
        }
        if event.source == "manual" {
            manual_count += 1;
        }
        event_dicts.push(dict);
    }

    let all_domains = [
        DOMAIN,
        WEIGHT_DOMAIN,
        GLP1_DOMAIN,
        "garmin",
        "workouts",
        LABS_DOMAIN,
        MEDICAL_DOMAIN,
        "nutrition",
        SKINCARE_DOMAIN,
        SUPP_DOMAIN,
        GENETICS_DOMAIN,
        BODY_DOMAIN,
    ];
    let total_count = event_dicts.len();

    Ok(json!({
        "events": event_dicts,
        "manual_count": manual_count,
        "total_count": total_count,
        "domains": all_domains,
        "kinds": ANNOTATION_KINDS,
        "today": format_date(today_local()),
    }))
}
