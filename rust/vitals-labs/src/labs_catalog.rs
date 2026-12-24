//! Lab marker catalog CRUD + unit-qualified marker routing.

use std::collections::HashMap;

use vitals_core::alerts_service;
use vitals_core::db::{Conn, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::db_now;

use crate::labs_data::{DIFFERENTIAL, RETEST_DUE_KEY};
use crate::labs_logic::{convertible, normalize_marker, unit_class, units_compatible};
use crate::labs_types::{MarkerInput, MarkerPatch};
use crate::models::{lab_marker_from_row, LabMarker};

pub async fn get_marker_by_id(conn: &mut Conn, id: i64) -> CoreResult<Option<LabMarker>> {
    let row = conn
        .query_one(
            "SELECT * FROM lab_markers WHERE id = ?",
            vitals_core::params![id],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(lab_marker_from_row(&r)?)),
        None => Ok(None),
    }
}

pub async fn get_marker(conn: &mut Conn, name: &str) -> CoreResult<Option<LabMarker>> {
    let name = normalize_marker(name);
    let row = conn
        .query_one(
            "SELECT * FROM lab_markers WHERE name = ?",
            vitals_core::params![name],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(lab_marker_from_row(&r)?)),
        None => Ok(None),
    }
}

/// Auto-create a catalog row on first sight; backfill null defaults but never
/// clobber a tier/defer the user has set.
pub async fn ensure_marker(
    conn: &mut Conn,
    name: &str,
    unit: Option<&str>,
    ref_low: Option<f64>,
    ref_high: Option<f64>,
) -> CoreResult<LabMarker> {
    let name = normalize_marker(name);
    if let Some(mut marker) = get_marker(conn, &name).await? {
        let mut changed = false;
        if marker.unit.is_none() && unit.is_some() {
            marker.unit = unit.map(|s| s.to_string());
            changed = true;
        }
        if marker.ref_low.is_none() && ref_low.is_some() {
            marker.ref_low = ref_low;
            changed = true;
        }
        if marker.ref_high.is_none() && ref_high.is_some() {
            marker.ref_high = ref_high;
            changed = true;
        }
        if changed {
            let now = db_now();
            conn.execute(
                "UPDATE lab_markers SET unit = ?, ref_low = ?, ref_high = ?, updated_at = ? WHERE id = ?",
                vec![
                    SqlVal::text_opt(marker.unit.clone()),
                    SqlVal::float_opt(marker.ref_low),
                    SqlVal::float_opt(marker.ref_high),
                    SqlVal::DateTime(now),
                    SqlVal::Int(marker.id),
                ],
            )
            .await?;
            marker.updated_at = Some(now);
        }
        return Ok(marker);
    }
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO lab_markers (domain, name, category, unit, ref_low, ref_high, tier, retest_interval_days, defer_until, note, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "labs".into(),
                name.into(),
                SqlVal::NullText,
                SqlVal::text_opt(unit.map(|s| s.to_string())),
                SqlVal::float_opt(ref_low),
                SqlVal::float_opt(ref_high),
                SqlVal::Int(2),
                SqlVal::NullInt,
                SqlVal::NullDate,
                SqlVal::NullText,
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    get_marker_by_id(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("created lab marker not found".to_string()))
}

/// Explicitly create a catalog marker.
pub async fn create_marker(conn: &mut Conn, input: MarkerInput) -> CoreResult<LabMarker> {
    let name = normalize_marker(&input.name);
    if name.is_empty() {
        return Err(CoreError::Validation("marker is required".to_string()));
    }
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO lab_markers (domain, name, category, unit, ref_low, ref_high, tier, retest_interval_days, defer_until, note, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "labs".into(),
                name.into(),
                SqlVal::text_opt(input.category),
                SqlVal::text_opt(input.unit),
                SqlVal::float_opt(input.ref_low),
                SqlVal::float_opt(input.ref_high),
                SqlVal::Int(input.tier.unwrap_or(2)),
                SqlVal::int_opt(input.retest_interval_days),
                SqlVal::date_opt(input.defer_until),
                SqlVal::text_opt(input.note),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    get_marker_by_id(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("created lab marker not found".to_string()))
}

/// Partial update of catalog metadata (only Some fields change).
pub async fn update_marker(
    conn: &mut Conn,
    marker_id: i64,
    patch: MarkerPatch,
) -> CoreResult<Option<LabMarker>> {
    let Some(mut row) = get_marker_by_id(conn, marker_id).await? else {
        return Ok(None);
    };
    if let Some(v) = patch.category {
        row.category = Some(v);
    }
    if let Some(v) = patch.unit {
        row.unit = Some(v);
    }
    if let Some(v) = patch.ref_low {
        row.ref_low = Some(v);
    }
    if let Some(v) = patch.ref_high {
        row.ref_high = Some(v);
    }
    if let Some(v) = patch.tier {
        row.tier = v;
    }
    if let Some(v) = patch.retest_interval_days {
        row.retest_interval_days = Some(v);
    }
    if let Some(v) = patch.defer_until {
        row.defer_until = Some(v);
    }
    if let Some(v) = patch.note {
        row.note = Some(v);
    }
    let now = db_now();
    conn.execute(
        "UPDATE lab_markers SET category = ?, unit = ?, ref_low = ?, ref_high = ?, tier = ?, retest_interval_days = ?, defer_until = ?, note = ?, updated_at = ? WHERE id = ?",
        vec![
            SqlVal::text_opt(row.category.clone()),
            SqlVal::text_opt(row.unit.clone()),
            SqlVal::float_opt(row.ref_low),
            SqlVal::float_opt(row.ref_high),
            SqlVal::Int(row.tier),
            SqlVal::int_opt(row.retest_interval_days),
            SqlVal::date_opt(row.defer_until),
            SqlVal::text_opt(row.note.clone()),
            SqlVal::DateTime(now),
            SqlVal::Int(marker_id),
        ],
    )
    .await?;
    row.updated_at = Some(now);
    Ok(Some(row))
}

pub async fn list_markers(conn: &mut Conn) -> CoreResult<Vec<LabMarker>> {
    let rows = conn
        .query_all("SELECT * FROM lab_markers ORDER BY name", vec![])
        .await?;
    rows.iter().map(lab_marker_from_row).collect()
}

pub async fn markers_map(conn: &mut Conn) -> CoreResult<HashMap<String, LabMarker>> {
    Ok(list_markers(conn)
        .await?
        .into_iter()
        .map(|m| (m.name.clone(), m))
        .collect())
}

pub(crate) async fn markers_or_query(conn: &mut Conn) -> CoreResult<HashMap<String, LabMarker>> {
    markers_map(conn).await
}

/// Pause the overdue-retest alert for a marker until `until`.
pub async fn defer_retest(
    conn: &mut Conn,
    marker: &str,
    until: jiff::civil::Date,
    note: Option<&str>,
) -> CoreResult<Option<LabMarker>> {
    let marker = normalize_marker(marker);
    let Some(row) = get_marker(conn, &marker).await? else {
        return Ok(None);
    };
    let now = db_now();
    conn.execute(
        "UPDATE lab_markers SET defer_until = ?, note = COALESCE(?, note), updated_at = ? WHERE id = ?",
        vec![
            SqlVal::Date(until),
            SqlVal::text_opt(note.map(|s| s.to_string())),
            SqlVal::DateTime(now),
            SqlVal::Int(row.id),
        ],
    )
    .await?;
    alerts_service::resolve_superseded(conn, RETEST_DUE_KEY, None, Some(&marker)).await?;
    get_marker_by_id(conn, row.id).await
}

/// The catalog marker a new result belongs to, given the unit it came in.
pub async fn marker_for_unit(
    conn: &mut Conn,
    marker: &str,
    unit: Option<&str>,
) -> CoreResult<String> {
    let name = normalize_marker(marker);
    if unit_class(unit).is_none() {
        return Ok(name);
    }
    let base = match name.strip_suffix(" %") {
        Some(stripped) => stripped.trim_end().to_string(),
        None => name.clone(),
    };
    if DIFFERENTIAL.contains(&base.as_str()) {
        return Ok(if unit_class(unit).as_deref() == Some("%") {
            format!("{base} %")
        } else {
            base
        });
    }

    let Some(cat) = get_marker(conn, &name).await? else {
        return Ok(name);
    };
    if units_compatible(cat.unit.as_deref(), unit) || convertible(&name, cat.unit.as_deref(), unit)
    {
        return Ok(name);
    }
    let prefix = format!("{name} (");
    let escaped_prefix = prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let like_pattern = format!("{escaped_prefix}%");
    let rows = conn
        .query_all(
            "SELECT * FROM lab_markers WHERE name LIKE ? ESCAPE '\\' ORDER BY id",
            vitals_core::params![like_pattern],
        )
        .await?;
    for row in rows {
        let variant = crate::models::lab_marker_from_row(&row)?;
        if variant.name.starts_with(&prefix) && units_compatible(variant.unit.as_deref(), unit) {
            return Ok(variant.name);
        }
    }
    Ok(format!("{name} ({})", unit.unwrap_or("").trim()))
}
