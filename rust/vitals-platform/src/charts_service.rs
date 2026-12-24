//! Charts service — custom metric charts and constructor.
//!
//! Ported from `vitals/services/charts_service.py`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use vitals_core::db::Conn;
use vitals_core::CoreResult;
use vitals_fitness::hevy_service;
use vitals_runtime::RedisHandle;
use vitals_settings::modules_service::EnabledModules;
use vitals_signals::timeline_service;

use crate::chart_data_service;
use crate::chart_registry::{self, ParamKind};
use crate::custom_charts_service;

/// Manual Timeline flags for each saved chart — the union of its series'
/// domains, deduped — plus supplement starts and stops when that module is on.
/// Each distinct domain is fetched once across all charts.
async fn overlays_by_chart(
    conn: &mut Conn,
    charts: &[Value],
    with_supplements: bool,
) -> CoreResult<HashMap<String, Vec<Value>>> {
    let mut domain_cache: HashMap<String, Vec<Value>> = HashMap::new();
    let mut result = HashMap::with_capacity(charts.len());
    for chart in charts {
        let Some(chart_id) = chart.get("id").and_then(Value::as_str) else {
            continue;
        };
        let mut domains: Vec<String> = Vec::new();
        if let Some(series) = chart.get("series").and_then(Value::as_array) {
            for s in series {
                if let Some(domain) = s.get("domain").and_then(Value::as_str) {
                    if !domain.is_empty() && !domains.iter().any(|d| d == domain) {
                        domains.push(domain.to_string());
                    }
                }
            }
        }

        let mut seen: HashSet<(String, Option<String>, String)> = HashSet::new();
        let mut merged: Vec<Value> = Vec::new();
        for domain in domains {
            let overlays = if let Some(cached) = domain_cache.get(&domain) {
                cached
            } else {
                let fetched =
                    timeline_service::overlays_for(conn, &domain, None, None, with_supplements)
                        .await?;
                domain_cache.entry(domain.clone()).or_insert(fetched)
            };
            for overlay in overlays {
                let start = overlay
                    .get("start")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let end = overlay
                    .get("end")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let label = overlay
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !seen.insert((start, end, label)) {
                    continue;
                }
                merged.push(overlay.clone());
            }
        }
        result.insert(chart_id.to_string(), merged);
    }
    Ok(result)
}

fn charts_need_hevy_catalog(charts: &[Value]) -> bool {
    charts.iter().any(|chart| {
        chart
            .get("series")
            .and_then(Value::as_array)
            .is_some_and(|series| {
                series.iter().any(|entry| {
                    let has_label = entry
                        .get("label")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    if has_label {
                        return false;
                    }
                    entry
                        .get("metric_key")
                        .and_then(Value::as_str)
                        .and_then(chart_registry::get)
                        .is_some_and(|f| f.param_kind == ParamKind::HevyExercise)
                })
            })
    })
}

/// Collect everything needed by the Charts dashboard in one round-trip.
pub async fn collect(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    enabled_modules: &EnabledModules,
    lang: &str,
) -> CoreResult<Value> {
    let catalog = chart_data_service::build_catalog(conn, enabled_modules, lang).await?;
    let saved_charts = custom_charts_service::list_charts(conn, redis).await;

    let mut overlays_map: HashMap<String, Vec<Value>> =
        if enabled_modules.get("timeline").copied().unwrap_or(true) {
            let with_supplements = enabled_modules.get("supplements").copied().unwrap_or(false);
            overlays_by_chart(conn, &saved_charts, with_supplements).await?
        } else {
            HashMap::new()
        };

    let hevy_exercises = if charts_need_hevy_catalog(&saved_charts) {
        Some(hevy_service::exercise_catalog(conn).await?)
    } else {
        None
    };

    let mut items = Vec::with_capacity(saved_charts.len());
    for chart in &saved_charts {
        let series = chart_data_service::resolve_chart_series_with_cache(
            conn,
            chart,
            lang,
            hevy_exercises.as_deref(),
        )
        .await?;
        let chart_id = chart
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let overlays = overlays_map.remove(&chart_id).unwrap_or_default();
        items.push(json!({
            "id": chart_id,
            "name": chart.get("name").cloned().unwrap_or(Value::Null),
            "normalize": chart.get("normalize").and_then(Value::as_bool).unwrap_or(false),
            "series": series,
            "overlays": overlays,
        }));
    }

    Ok(json!({
        "charts": items,
        "catalog": catalog,
        "count": items.len(),
        "empty": items.is_empty(),
    }))
}

/// Create a new custom chart configuration.
pub async fn create_chart(
    conn: &mut Conn,
    name: &str,
    series: &[Value],
    normalize: bool,
    redis: Option<&RedisHandle>,
) -> CoreResult<Value> {
    custom_charts_service::create_chart(conn, name, series, normalize, redis).await
}

/// Delete a saved custom chart.
pub async fn delete_chart(
    conn: &mut Conn,
    chart_id: &str,
    redis: Option<&RedisHandle>,
) -> CoreResult<bool> {
    custom_charts_service::delete_chart(conn, chart_id, redis).await
}
