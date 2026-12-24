//! Full Labs dashboard view collection.

use std::collections::HashMap;

use serde_json::{json, Value};

use vitals_core::db::Conn;
use vitals_core::errors::CoreResult;
use vitals_core::timeutils::{format_date, today_local};

use crate::labs_alerts::refresh_alerts;
use crate::labs_catalog::list_markers;
use crate::labs_logic::{effective_flag, is_out_of_range, round_decimals};
use crate::models::{lab_result_from_row, LabMarker, LabResult};

async fn collect_inner(conn: &mut Conn) -> CoreResult<(Value, Vec<LabMarker>)> {
    let today = today_local();
    let all_rows = conn
        .query_all("SELECT * FROM lab_results ORDER BY date, id", vec![])
        .await?;
    let all_results: Vec<LabResult> = all_rows
        .iter()
        .map(lab_result_from_row)
        .collect::<CoreResult<Vec<_>>>()?;
    let mut history_by_marker: HashMap<String, Vec<LabResult>> = HashMap::new();
    for row in &all_results {
        history_by_marker
            .entry(row.marker.clone())
            .or_default()
            .push(row.clone());
    }
    let mut latest_results: Vec<LabResult> = history_by_marker
        .values()
        .filter_map(|rows| rows.last().cloned())
        .collect();
    latest_results.sort_by_key(|r| std::cmp::Reverse((r.date, r.id)));

    let catalog_list = list_markers(conn).await?;
    let markers_catalog: HashMap<String, LabMarker> = catalog_list
        .iter()
        .map(|m| (m.name.clone(), m.clone()))
        .collect();
    refresh_alerts(
        conn,
        None,
        Some(latest_results.clone()),
        Some(markers_catalog.clone()),
    )
    .await?;

    let mut latest_sorted = latest_results;
    latest_sorted.sort_by(|a, b| {
        let fa = effective_flag(a, markers_catalog.get(&a.marker));
        let fb = effective_flag(b, markers_catalog.get(&b.marker));
        let ka = (is_out_of_range(fa.as_deref()), a.date);
        let kb = (is_out_of_range(fb.as_deref()), b.date);
        kb.cmp(&ka)
    });

    let latest_date = latest_sorted
        .first()
        .map(|r| format_date(r.date))
        .unwrap_or_else(|| format_date(today));
    let latest_lab = match latest_sorted.first() {
        Some(r) => match r.lab_name.as_deref() {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => "Инвитро".to_string(),
        },
        None => "—".to_string(),
    };
    let latest_source = match latest_sorted.first() {
        Some(r) => {
            if r.source.is_empty() {
                "PDF".to_string()
            } else {
                r.source.clone()
            }
        }
        None => "PDF".to_string(),
    };

    let mut markers_out = Vec::new();
    for r in &latest_sorted {
        let m_cat = markers_catalog.get(&r.marker);
        let history_rows = history_by_marker
            .get(&r.marker)
            .cloned()
            .unwrap_or_default();

        let cat_key_raw = m_cat
            .and_then(|m| m.category.clone())
            .unwrap_or_default()
            .to_lowercase();
        let (cat_key, cat_name) = if cat_key_raw.is_empty() {
            let name_lower = r.marker.to_lowercase();
            let has_any = |keys: &[&str]| keys.iter().any(|k| name_lower.contains(k));
            if has_any(&[
                "тестостерон",
                "ттг",
                "т4",
                "эстрадиол",
                "прогестерон",
                "пролактин",
                "фсг",
                "лг",
                "инсулин",
                "гспг",
            ]) {
                ("hormones".to_string(), "Гормоны".to_string())
            } else if has_any(&["витамин", "ферритин", "b12", "железо", "цинк", "магний"])
            {
                ("vitamins".to_string(), "Витамины".to_string())
            } else {
                ("metabolism".to_string(), "Метаболизм".to_string())
            }
        } else {
            (
                cat_key_raw,
                m_cat.and_then(|m| m.category.clone()).unwrap_or_default(),
            )
        };

        let lo = r.ref_low.or_else(|| m_cat.and_then(|m| m.ref_low));
        let hi = r.ref_high.or_else(|| m_cat.and_then(|m| m.ref_high));
        let chart_lo = lo.unwrap_or(0.0);
        let chart_hi = hi.unwrap_or_else(|| {
            let candidate = r.value.max(chart_lo);
            if candidate > 0.0 {
                candidate * 1.3
            } else {
                1.0
            }
        });
        let span = if chart_hi > chart_lo {
            chart_hi - chart_lo
        } else {
            chart_hi.max(1.0)
        };
        let min_val = (chart_lo - span * 0.3).max(0.0);
        let max_val = chart_hi + span * 0.3;
        let decimals = if r.value < 1.0 {
            2
        } else if r.value < 100.0 {
            1
        } else {
            0
        };

        let mut hist_list: Vec<Value> = history_rows
            .iter()
            .map(|h| json!({"dateIso": format_date(h.date), "value": h.value}))
            .collect();
        if hist_list.is_empty() {
            hist_list.push(json!({"dateIso": format_date(r.date), "value": r.value}));
        }

        markers_out.push(json!({
            "id": r.id.to_string(),
            "name": r.marker,
            "groupKey": cat_key,
            "group": cat_name,
            "unit": r.unit.clone().unwrap_or_default(),
            "value": r.value,
            "lo": lo,
            "hi": hi,
            "min": round_decimals(min_val, 2),
            "max": round_decimals(max_val, 2),
            "decimals": decimals,
            "history": hist_list,
        }));
    }

    let data = json!({
        "collectedIso": latest_date,
        "lab": latest_lab,
        "source": latest_source,
        "markers": markers_out,
    });
    Ok((data, catalog_list))
}

/// Collect everything needed by the Labs dashboard in one round-trip.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    let (data, _) = collect_inner(conn).await?;
    Ok(data)
}

/// Dashboard payload plus the marker catalog entries the screen needs
/// (matches the `/api/v1/labs` view response).
pub async fn collect_with_catalog(conn: &mut Conn) -> CoreResult<Value> {
    let (mut data, catalog_list) = collect_inner(conn).await?;
    let catalog: Vec<Value> = catalog_list
        .into_iter()
        .map(|m| {
            json!({
                "name": m.name,
                "tier": m.tier,
                "retestIntervalDays": m.retest_interval_days,
                "deferUntil": m.defer_until.map(format_date),
            })
        })
        .collect();
    if let Some(obj) = data.as_object_mut() {
        obj.insert("catalog".to_string(), Value::Array(catalog));
    }
    Ok(data)
}
