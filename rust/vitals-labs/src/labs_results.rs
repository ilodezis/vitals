//! Lab result CRUD, history, latest-per-marker and conflict resolver items.

use std::collections::HashSet;

use serde_json::{json, Value};
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::{db_now, format_date};

use crate::labs_alerts::refresh_alerts;
use crate::labs_catalog::{ensure_marker, list_markers, marker_for_unit, markers_map};
use crate::labs_data::VALUE_ABS_MAX;
use crate::labs_logic::{
    effective_flag, effective_range, group_lab_results, lab_flag, normalize_marker, rule_value,
    units_compatible, LabsGrouping,
};
use crate::labs_types::{HistoryPoint, NewLabResult, UpdateLabResult};
use crate::models::{lab_result_from_row, LabMarker, LabResult};

pub async fn get_result(conn: &mut Conn, id: i64) -> CoreResult<Option<LabResult>> {
    let row = conn
        .query_one(
            "SELECT * FROM lab_results WHERE id = ?",
            vitals_core::params![id],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(lab_result_from_row(&r)?)),
        None => Ok(None),
    }
}

fn validate_ref_range(marker: &str, ref_low: Option<f64>, ref_high: Option<f64>) -> CoreResult<()> {
    if let Some(lo) = ref_low {
        if !lo.is_finite() {
            return Err(CoreError::Validation(format!(
                "invalid ref_low for {marker}: {lo:?}"
            )));
        }
    }
    if let Some(hi) = ref_high {
        if !hi.is_finite() {
            return Err(CoreError::Validation(format!(
                "invalid ref_high for {marker}: {hi:?}"
            )));
        }
    }
    if let (Some(lo), Some(hi)) = (ref_low, ref_high) {
        if lo > hi {
            return Err(CoreError::Validation(format!(
                "ref_low ({lo}) must be <= ref_high ({hi}) for {marker}"
            )));
        }
    }
    Ok(())
}

/// Record a marker value, computing its flag and ensuring its catalog row.
pub async fn add_result(conn: &mut Conn, input: NewLabResult) -> CoreResult<LabResult> {
    add_result_inner(conn, input, true).await
}

pub(crate) async fn add_result_inner(
    conn: &mut Conn,
    input: NewLabResult,
    reconcile_after: bool,
) -> CoreResult<LabResult> {
    let marker = normalize_marker(&input.marker);
    if marker.is_empty() {
        return Err(CoreError::Validation("marker is required".to_string()));
    }
    if !input.value.is_finite() || input.value.abs() > VALUE_ABS_MAX {
        return Err(CoreError::Validation(format!(
            "implausible lab value for {marker}: {:?}",
            input.value
        )));
    }
    validate_ref_range(&marker, input.ref_low, input.ref_high)?;
    let marker = marker_for_unit(conn, &marker, input.unit.as_deref()).await?;
    let catalog = ensure_marker(
        conn,
        &marker,
        input.unit.as_deref(),
        input.ref_low,
        input.ref_high,
    )
    .await?;
    let (eff_low, eff_high) = if input.ref_low.is_none()
        && input.ref_high.is_none()
        && units_compatible(catalog.unit.as_deref(), input.unit.as_deref())
    {
        (catalog.ref_low, catalog.ref_high)
    } else {
        (input.ref_low, input.ref_high)
    };
    let stored_unit: Option<String> = match &input.unit {
        Some(u) if !u.is_empty() => Some(u.clone()),
        _ => catalog.unit.clone(),
    };
    let flag = lab_flag(
        &marker,
        input.value,
        stored_unit.as_deref(),
        eff_low,
        eff_high,
    );

    if flag.as_deref() != Some("suspect") {
        let proposed = json!({
            "marker": marker,
            "value": rule_value(&marker, input.value, stored_unit.as_deref()),
            "flag": flag,
        });
        conflict_engine::enforce(
            conn,
            "labs",
            Some(proposed),
            input.override_conflict,
            &format!("labs:{marker}"),
            false,
        )
        .await?;
    }

    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, lab_name, raw_payload_id, note, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Date(input.date),
                "labs".into(),
                input.source.into(),
                marker.into(),
                SqlVal::Float(input.value),
                SqlVal::text_opt(stored_unit),
                SqlVal::float_opt(eff_low),
                SqlVal::float_opt(eff_high),
                SqlVal::text_opt(flag),
                SqlVal::text_opt(input.lab_name),
                SqlVal::int_opt(input.raw_payload_id),
                SqlVal::text_opt(input.note),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    if reconcile_after {
        conflict_engine::reconcile(conn, "labs").await?;
    }
    get_result(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("created lab result not found".to_string()))
}

/// Correct an existing result; only Some fields change and flag/alerts refresh.
pub async fn update_result(
    conn: &mut Conn,
    result_id: i64,
    patch: UpdateLabResult,
) -> CoreResult<Option<LabResult>> {
    update_result_with_override(conn, result_id, patch, false).await
}

/// Correct an existing result with explicit conflict-engine override control.
pub async fn update_result_with_override(
    conn: &mut Conn,
    result_id: i64,
    patch: UpdateLabResult,
    override_conflict: bool,
) -> CoreResult<Option<LabResult>> {
    let Some(mut row) = get_result(conn, result_id).await? else {
        return Ok(None);
    };
    let marker_or_unit_changed = patch.marker.is_some() || patch.unit.is_some();
    if let Some(marker) = &patch.marker {
        let normalized = normalize_marker(marker);
        if normalized.is_empty() {
            return Err(CoreError::Validation("marker is required".to_string()));
        }
        row.marker = normalized;
    }
    if let Some(value) = patch.value {
        if !value.is_finite() || value.abs() > VALUE_ABS_MAX {
            return Err(CoreError::Validation(format!(
                "implausible lab value for {}: {:?}",
                row.marker, value
            )));
        }
        row.value = value;
    }
    if let Some(on_date) = patch.on_date {
        row.date = on_date;
    }
    if let Some(unit) = patch.unit {
        row.unit = if unit.trim().is_empty() {
            None
        } else {
            Some(unit)
        };
    }
    if let Some(v) = patch.ref_low {
        row.ref_low = Some(v);
    }
    if let Some(v) = patch.ref_high {
        row.ref_high = Some(v);
    }
    validate_ref_range(&row.marker, row.ref_low, row.ref_high)?;
    if let Some(v) = patch.lab_name {
        row.lab_name = Some(v);
    }
    if let Some(v) = patch.note {
        row.note = Some(v);
    }

    if marker_or_unit_changed {
        row.marker = marker_for_unit(conn, &row.marker, row.unit.as_deref()).await?;
    }

    let catalog = ensure_marker(
        conn,
        &row.marker,
        row.unit.as_deref(),
        row.ref_low,
        row.ref_high,
    )
    .await?;
    if row.ref_low.is_none() {
        row.ref_low = catalog.ref_low;
    }
    if row.ref_high.is_none() {
        row.ref_high = catalog.ref_high;
    }
    row.flag = lab_flag(
        &row.marker,
        row.value,
        row.unit.as_deref(),
        row.ref_low,
        row.ref_high,
    );

    if row.flag.as_deref() != Some("suspect") {
        let proposed = json!({
            "marker": row.marker,
            "value": rule_value(&row.marker, row.value, row.unit.as_deref()),
            "flag": row.flag,
        });
        conflict_engine::enforce(
            conn,
            "labs",
            Some(proposed),
            override_conflict,
            &format!("labs:{}", row.marker),
            false,
        )
        .await?;
    }

    let now = db_now();
    conn.execute(
        "UPDATE lab_results SET marker = ?, value = ?, unit = ?, ref_low = ?, ref_high = ?, flag = ?, lab_name = ?, note = ?, date = ?, updated_at = ? WHERE id = ?",
        vec![
            row.marker.clone().into(),
            SqlVal::Float(row.value),
            SqlVal::text_opt(row.unit.clone()),
            SqlVal::float_opt(row.ref_low),
            SqlVal::float_opt(row.ref_high),
            SqlVal::text_opt(row.flag.clone()),
            SqlVal::text_opt(row.lab_name.clone()),
            SqlVal::text_opt(row.note.clone()),
            SqlVal::Date(row.date),
            SqlVal::DateTime(now),
            SqlVal::Int(result_id),
        ],
    )
    .await?;
    row.updated_at = Some(now);

    refresh_alerts(conn, None, None, None).await?;
    conflict_engine::reconcile(conn, "labs").await?;
    get_result(conn, result_id).await
}

/// Newest first; `end` anchors the read at a date instead of "now".
pub async fn list_results(
    conn: &mut Conn,
    marker: Option<&str>,
    end: Option<jiff::civil::Date>,
    limit: i64,
) -> CoreResult<Vec<LabResult>> {
    list_results_range(conn, marker, None, end, limit).await
}

/// Newest first for an optional marker and date range (both ends inclusive).
pub async fn list_results_range(
    conn: &mut Conn,
    marker: Option<&str>,
    start: Option<jiff::civil::Date>,
    end: Option<jiff::civil::Date>,
    limit: i64,
) -> CoreResult<Vec<LabResult>> {
    let mut sql = String::from("SELECT * FROM lab_results");
    let mut wheres: Vec<String> = Vec::new();
    let mut params: Vec<SqlVal> = Vec::new();
    if let Some(marker) = marker.filter(|m| !m.is_empty()) {
        let marker = normalize_marker(marker);
        wheres.push("marker = ?".to_string());
        params.push(marker.into());
    }
    if let Some(start) = start {
        wheres.push("date >= ?".to_string());
        params.push(SqlVal::Date(start));
    }
    if let Some(end) = end {
        wheres.push("date <= ?".to_string());
        params.push(SqlVal::Date(end));
    }
    if !wheres.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&wheres.join(" AND "));
    }
    sql.push_str(" ORDER BY date DESC, id DESC LIMIT ?");
    params.push(SqlVal::Int(limit));
    let rows = conn.query_all(&sql, params).await?;
    rows.iter().map(lab_result_from_row).collect()
}

/// Chronological series for one marker with flags/ranges as they read now.
/// Merges rows whose names normalize to the same marker (e.g. `ё`/`е` spellings).
pub async fn marker_history(conn: &mut Conn, marker: &str) -> CoreResult<Vec<HistoryPoint>> {
    let target = normalize_marker(marker);
    let rows = conn
        .query_all("SELECT * FROM lab_results ORDER BY date, id", vec![])
        .await?;
    let catalog_map = markers_map(conn).await?;
    let norm_catalog: std::collections::HashMap<String, &LabMarker> = catalog_map
        .values()
        .map(|m| (normalize_marker(&m.name), m))
        .collect();
    let catalog = catalog_map
        .get(&target)
        .or_else(|| norm_catalog.get(&target).copied());
    let mut out = Vec::new();
    for row in rows {
        let r = lab_result_from_row(&row)?;
        if normalize_marker(&r.marker) != target {
            continue;
        }
        let cat = catalog_map.get(&r.marker).or(catalog);
        let (ref_low, ref_high) = effective_range(&r, cat);
        out.push(HistoryPoint {
            date: format_date(r.date),
            value: r.value,
            flag: effective_flag(&r, cat),
            ref_low,
            ref_high,
        });
    }
    Ok(out)
}

/// Group all stored lab results into freshness buckets (`latest`, `retest`,
/// `archive`) using effective flags against the marker catalog.
pub async fn grouping(conn: &mut Conn) -> CoreResult<LabsGrouping> {
    let rows = conn
        .query_all("SELECT * FROM lab_results ORDER BY date, id", vec![])
        .await?;
    let all_results: Vec<LabResult> = rows
        .iter()
        .map(lab_result_from_row)
        .collect::<CoreResult<Vec<_>>>()?;
    let catalog = markers_map(conn).await?;
    Ok(group_lab_results(&all_results, &catalog))
}

/// The most recent result for each marker (table + alert source).
pub async fn latest_per_marker(conn: &mut Conn) -> CoreResult<Vec<LabResult>> {
    let rows = conn
        .query_all(
            "SELECT * FROM lab_results ORDER BY date DESC, id DESC",
            vec![],
        )
        .await?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let r = lab_result_from_row(&row)?;
        if seen.insert(r.marker.clone()) {
            out.push(r);
        }
    }
    Ok(out)
}

/// Conflict-engine resolver: latest value+flag per marker as match items.
pub async fn resolve_latest(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let latest = latest_per_marker(conn).await?;
    let catalog = markers_map(conn).await?;
    let mut items = Vec::new();
    for r in latest {
        let flag = effective_flag(&r, catalog.get(&r.marker));
        if flag.as_deref() == Some("suspect") {
            continue; // a misread value must not trip a safety rule
        }
        items.push(json!({
            "marker": r.marker,
            "value": rule_value(&r.marker, r.value, r.unit.as_deref()),
            "flag": flag,
        }));
    }
    Ok(items)
}

pub async fn delete_result(conn: &mut Conn, result_id: i64) -> CoreResult<bool> {
    delete_result_inner(conn, result_id, true).await
}

async fn delete_result_inner(
    conn: &mut Conn,
    result_id: i64,
    reconcile_after: bool,
) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM lab_results WHERE id = ?",
            vitals_core::params![result_id],
        )
        .await?;
    if affected == 0 {
        return Ok(false);
    }
    if reconcile_after {
        conflict_engine::reconcile(conn, "labs").await?;
    }
    Ok(true)
}

/// Add several results in one call (conflict errors propagate).
pub async fn bulk_add_results(
    conn: &mut Conn,
    inputs: Vec<NewLabResult>,
) -> CoreResult<Vec<LabResult>> {
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        out.push(add_result_inner(conn, input, false).await?);
    }
    if !out.is_empty() {
        conflict_engine::reconcile(conn, "labs").await?;
    }
    Ok(out)
}

/// Delete several results; returns how many existed and were removed.
pub async fn bulk_delete_results(conn: &mut Conn, ids: &[i64]) -> CoreResult<usize> {
    let mut deleted = 0usize;
    for id in ids {
        if delete_result_inner(conn, *id, false).await? {
            deleted += 1;
        }
    }
    if deleted > 0 {
        conflict_engine::reconcile(conn, "labs").await?;
    }
    Ok(deleted)
}

/// Convenience lookup used by the detailed marker view helper.
pub async fn list_markers_for_view(conn: &mut Conn) -> CoreResult<Vec<LabMarker>> {
    list_markers(conn).await
}
