//! Out-of-range + overdue-retest alert refresh (AlertBook semantics).

use jiff::civil::Date;
use jiff::Span;
use std::collections::{HashMap, HashSet};

use vitals_core::alerts_service::AlertBook;
use vitals_core::db::Conn;
use vitals_core::errors::CoreResult;
use vitals_core::i18n;
use vitals_core::timeutils::{format_date, today_local};

use crate::labs_catalog::markers_or_query;
use crate::labs_data::{OUT_OF_RANGE_KEY, RETEST_DUE_KEY};
use crate::labs_logic::{
    effective_flag, format_general, group_lab_results, is_critical, is_out_of_range,
};
use crate::models::{LabMarker, LabResult};

/// Raise/clear out-of-range + overdue-retest alerts from the latest values.
/// Idempotent; each alert is bound to the specific LabResult row via
/// `entity_ref = "{marker}:{result_id}"`, so a dismissal sticks forever for
/// that row — only a new result for the marker can raise it again.
pub async fn refresh_alerts(
    conn: &mut Conn,
    on_date: Option<Date>,
    latest: Option<Vec<LabResult>>,
    markers: Option<HashMap<String, LabMarker>>,
) -> CoreResult<()> {
    let today = on_date.unwrap_or_else(today_local);
    let markers = match markers {
        Some(m) => m,
        None => markers_or_query(conn).await?,
    };
    // One result per marker as the Labs screen groups them, so two spellings of
    // one test don't alert twice.
    let latest = match latest {
        Some(v) => v,
        None => {
            let per_name = crate::labs_results::latest_per_marker(conn).await?;
            group_lab_results(&per_name, &markers)
                .items
                .into_iter()
                .map(|item| item.result)
                .collect()
        }
    };
    let mut book = AlertBook::load(conn, &[OUT_OF_RANGE_KEY, RETEST_DUE_KEY]).await?;
    let current: HashSet<String> = latest
        .iter()
        .map(|r| format!("{}:{}", r.marker, r.id))
        .collect();
    for key in [OUT_OF_RANGE_KEY, RETEST_DUE_KEY] {
        book.resolve_orphans(conn, key, &current).await?;
    }

    for r in &latest {
        let key = OUT_OF_RANGE_KEY;
        let entity = format!("{}:{}", r.marker, r.id);
        let marker_row = markers.get(&r.marker);
        let flag = effective_flag(r, marker_row);
        book.resolve_superseded(conn, key, Some(&entity), Some(&r.marker))
            .await?;
        if is_out_of_range(flag.as_deref()) {
            if !book.was_ever_dismissed(key, &entity)? {
                let tier = marker_row.map(|m| m.tier).unwrap_or(2);
                let critical = is_critical(flag.as_deref()) || tier == 1;
                let severity = if critical { "warn" } else { "info" };
                let flag_str = flag.clone().unwrap_or_default();
                let value_str = i18n::decimal(&format_general(r.value));
                let unit_str = match r.unit.as_deref() {
                    Some(u) if !u.is_empty() => format!(" {u}"),
                    _ => String::new(),
                };
                let flag_label = i18n::t(&format!("enum.flag.{flag_str}"), &[]);
                let message = i18n::t(
                    "alert.lab_out_of_range",
                    &[
                        ("marker", r.marker.clone()),
                        ("value", value_str),
                        ("unit", unit_str),
                        ("flag", flag_label),
                    ],
                );
                book.raise_alert(conn, "labs", severity, &message, key, &entity)
                    .await?;
            }
        } else {
            book.resolve_by_key(conn, key, &entity).await?;
        }

        // Overdue retest (respecting a deferral) — bound to the same row.
        if let Some(marker_row) = marker_row {
            if let Some(days) = marker_row.retest_interval_days {
                if days != 0 {
                    let Some(due) = Span::new()
                        .try_days(days)
                        .ok()
                        .and_then(|s| r.date.checked_add(s).ok())
                    else {
                        continue;
                    };
                    let deferred = marker_row.defer_until.map(|d| d >= today).unwrap_or(false);
                    book.resolve_superseded(conn, RETEST_DUE_KEY, Some(&entity), Some(&r.marker))
                        .await?;
                    if today > due && !deferred {
                        if book.was_ever_dismissed(RETEST_DUE_KEY, &entity)? {
                            continue;
                        }
                        let message = i18n::t(
                            "alert.lab_retest",
                            &[("marker", r.marker.clone()), ("date", format_date(r.date))],
                        );
                        book.raise_alert(conn, "labs", "info", &message, RETEST_DUE_KEY, &entity)
                            .await?;
                    } else {
                        book.resolve_by_key(conn, RETEST_DUE_KEY, &entity).await?;
                    }
                }
            }
        }
    }
    Ok(())
}
