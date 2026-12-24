//! Custom chart builder — data access layer.
//!
//! Bridges the declarative registry ([`crate::chart_registry`]) to actual rows:
//! builds the picklist catalog for the builder UI, resolves one metric+param to
//! a plain time series, and resolves a whole saved chart config to render-ready
//! series (`label`/`unit`/`points`).

use serde_json::{json, Value};
use vitals_core::body_metrics;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::{CoreError, CoreResult};
use vitals_fitness::hevy_service;
use vitals_labs::labs_service;
use vitals_weight::body_scan_service;

use crate::chart_registry::{self, Aggregate, MetricField, ParamKind};
use crate::custom_charts_service::ChartConfigError;
use crate::util;

fn aggregate_sql(aggregate: Aggregate) -> &'static str {
    match aggregate {
        Aggregate::Avg => "AVG",
        Aggregate::Sum => "SUM",
        Aggregate::Max => "MAX",
        Aggregate::Min => "MIN",
    }
}

/// Nested `{domain: {label, metrics: [{key, label, unit, param_kind, params}]}}`
/// for the chart-builder UI. Domains gated behind a disabled Optional module
/// are omitted entirely.
pub async fn build_catalog(
    conn: &mut Conn,
    enabled_modules: &vitals_settings::modules_service::EnabledModules,
    lang: &str,
) -> CoreResult<Value> {
    let mut catalog = serde_json::Map::new();
    for domain in chart_registry::all_domains() {
        let fields = chart_registry::metrics_for_domain(domain);
        let gate_key = fields.iter().find_map(|f| f.module_key);
        if let Some(gate) = gate_key {
            if !enabled_modules.get(gate).copied().unwrap_or(false) {
                continue;
            }
        }

        let mut metrics: Vec<Value> = Vec::new();
        for field in fields {
            let mut entry = json!({
                "key": field.key,
                "label": field.label(lang),
                "unit": field.unit,
                "param_kind": field.param_kind.as_str(),
            });
            match field.param_kind {
                ParamKind::LabsMarker => {
                    let markers = labs_service::list_markers(conn).await?;
                    let params: Vec<Value> = markers
                        .iter()
                        .map(|m| json!({"value": m.name, "label": m.name}))
                        .collect();
                    entry["params"] = Value::Array(params);
                }
                ParamKind::HevyExercise => {
                    let exercises = hevy_service::exercise_catalog(conn).await?;
                    let params: Vec<Value> = exercises
                        .iter()
                        .map(|e| {
                            json!({
                                "value": e.get("exercise_template_id").cloned().unwrap_or(Value::Null),
                                "label": e.get("title").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect();
                    entry["params"] = Value::Array(params);
                }
                ParamKind::BodyScanMetric => {
                    let params = body_scan_service::available_metrics(conn).await?;
                    entry["params"] = Value::Array(params);
                }
                ParamKind::None => {}
            }
            metrics.push(entry);
        }

        catalog.insert(
            domain.to_string(),
            json!({
                "label": chart_registry::domain_label(domain, lang),
                "metrics": metrics,
            }),
        );
    }
    Ok(Value::Object(catalog))
}

fn simple_series_sql(is_postgres: bool, field: &MetricField) -> CoreResult<String> {
    let table = field
        .table
        .filter(|t| !t.is_empty())
        .ok_or_else(|| CoreError::Internal(format!("metric '{}' missing table", field.key)))?;
    let column = field
        .column
        .filter(|c| !c.is_empty())
        .ok_or_else(|| CoreError::Internal(format!("metric '{}' missing column", field.key)))?;
    let agg = aggregate_sql(field.aggregate);
    // PostgreSQL AVG(integer) returns NUMERIC, which the dynamic decoder does
    // not decode into an f64 (it would silently become JSON null and drop every
    // point). Cast the aggregate to float8 so integer Garmin metrics work while
    // keeping SQLite's REAL semantics unchanged.
    let value_expr = if is_postgres {
        format!("CAST({agg}(\"{column}\") AS DOUBLE PRECISION)")
    } else {
        format!("{agg}(\"{column}\")")
    };
    let mut sql = format!(
        "SELECT date AS d, {value_expr} AS v FROM \"{table}\" WHERE \"{column}\" IS NOT NULL"
    );
    if field.active_weights_only {
        sql.push_str(" AND superseded = false");
    }
    sql.push_str(" GROUP BY date ORDER BY date");
    Ok(sql)
}

/// Generic `GROUP BY date` + aggregate for a plain-column metric.
async fn simple_series(conn: &mut Conn, field: &MetricField) -> CoreResult<Vec<Value>> {
    let sql = simple_series_sql(conn.is_postgres(), field)?;
    let rows = conn.query_all(&sql, vec![]).await?;

    let mut points = Vec::new();
    for row in rows {
        let Some(on_date) = row.date("d") else {
            continue;
        };
        let Some(raw_value) = row.opt_float("v") else {
            continue;
        };
        let mut value = raw_value;
        value = field.transform.apply(value);
        points.push(json!({
            "date": util::date_str(on_date),
            "value": util::round_to(value, 3),
        }));
    }
    Ok(points)
}

/// Resolve one metric (+ optional param) to `[{date, value}]`, dispatching by
/// `param_kind`. Unknown metric keys and missing params are validation errors.
pub async fn series_for(
    conn: &mut Conn,
    metric_key: &str,
    param: Option<&str>,
) -> Result<Vec<Value>, CoreError> {
    let Some(field) = chart_registry::get(metric_key) else {
        return Err(CoreError::Validation(format!(
            "unknown metric key '{metric_key}'"
        )));
    };
    if field.param_kind == ParamKind::None {
        return simple_series(conn, field).await;
    }
    let Some(param) = param.filter(|p| !p.is_empty()) else {
        return Err(CoreError::Validation(format!(
            "metric '{metric_key}' requires a param"
        )));
    };

    match field.param_kind {
        ParamKind::LabsMarker => {
            let rows = labs_service::marker_history(conn, param).await?;
            Ok(rows
                .into_iter()
                .filter(|r| r.value.is_finite())
                .map(|r| json!({"date": r.date, "value": r.value}))
                .collect())
        }
        ParamKind::HevyExercise => {
            let rows = hevy_service::working_weight_series(conn, param).await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let date = r.get("date").and_then(Value::as_str)?;
                    let value = util::as_f64(r.get("weight_kg"))?;
                    Some(json!({"date": date, "value": value}))
                })
                .collect())
        }
        ParamKind::BodyScanMetric => {
            let (metric_key_part, segment) = match param.split_once(':') {
                Some((key, seg)) => (key, seg),
                None => (param, ""),
            };
            let segment_opt = if segment.is_empty() {
                None
            } else {
                Some(segment)
            };
            let rows =
                body_scan_service::metric_history(conn, metric_key_part, segment_opt, None, None)
                    .await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let date = r.get("date").and_then(Value::as_str)?;
                    let value = util::as_f64(r.get("value"))?;
                    Some(json!({"date": date, "value": value}))
                })
                .collect())
        }
        ParamKind::None => unreachable!(),
    }
}

/// The series's unit — a data-driven lookup for the two domains whose unit
/// varies per parameter, a constant from the registry for everything else.
async fn unit_for(
    conn: &mut Conn,
    field: &MetricField,
    param: Option<&str>,
) -> CoreResult<Option<String>> {
    if field.param_kind == ParamKind::LabsMarker {
        if let Some(param) = param.filter(|p| !p.is_empty()) {
            let marker = labs_service::get_marker(conn, param).await?;
            return Ok(marker.and_then(|m| m.unit));
        }
    }
    if field.param_kind == ParamKind::BodyScanMetric {
        if let Some(param) = param.filter(|p| !p.is_empty()) {
            let key = param.split(':').next().unwrap_or(param);
            return Ok(body_metrics::metric_def(key)
                .and_then(|spec| spec.unit)
                .map(str::to_string));
        }
    }
    Ok(field.unit.map(str::to_string))
}

fn segment_label(segment: &str, lang: &str) -> String {
    if lang == "ru" {
        return body_scan_service::segment_label_ru(segment)
            .unwrap_or(segment)
            .to_string();
    }
    match segment {
        "left_arm" => "Left arm".to_string(),
        "right_arm" => "Right arm".to_string(),
        "left_leg" => "Left leg".to_string(),
        "right_leg" => "Right leg".to_string(),
        "trunk" => "Trunk".to_string(),
        other => other.replace('_', " "),
    }
}

/// Human-readable default label for a series with no explicit `label`.
async fn auto_label(
    conn: &mut Conn,
    field: &MetricField,
    param: Option<&str>,
    lang: &str,
    hevy_catalog: Option<&[Value]>,
) -> CoreResult<String> {
    match field.param_kind {
        ParamKind::None => Ok(field.label(lang).to_string()),
        ParamKind::LabsMarker => Ok(param
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| field.label(lang).to_string())),
        ParamKind::HevyExercise => {
            if let Some(param) = param.filter(|p| !p.is_empty()) {
                let owned;
                let exercises: &[Value] = match hevy_catalog {
                    Some(cached) => cached,
                    None => {
                        owned = hevy_service::exercise_catalog(conn).await?;
                        &owned
                    }
                };
                for e in exercises {
                    if e.get("exercise_template_id").and_then(Value::as_str) == Some(param) {
                        return Ok(e
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or(param)
                            .to_string());
                    }
                }
                return Ok(param.to_string());
            }
            Ok(field.label(lang).to_string())
        }
        ParamKind::BodyScanMetric => {
            let param = param.unwrap_or_default();
            let (metric_key, segment) = match param.split_once(':') {
                Some((key, seg)) => (key, seg),
                None => (param, ""),
            };
            let mut label = body_metrics::display_name(metric_key, lang)
                .map(str::to_string)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if metric_key.is_empty() {
                        None
                    } else {
                        Some(metric_key.to_string())
                    }
                })
                .unwrap_or_else(|| field.label(lang).to_string());
            if !segment.is_empty() {
                let seg_label = segment_label(segment, lang);
                label = format!("{label} — {seg_label}");
            }
            Ok(label)
        }
    }
}

/// Resolve every series of one saved chart config to render-ready dicts. A
/// series whose `metric_key` no longer exists is skipped rather than raising.
pub async fn resolve_chart_series(
    conn: &mut Conn,
    config: &Value,
    lang: &str,
) -> CoreResult<Vec<Value>> {
    resolve_chart_series_with_cache(conn, config, lang, None).await
}

/// Same as [`resolve_chart_series`], reusing a preloaded Hevy exercise catalog
/// when the caller resolves multiple charts.
pub async fn resolve_chart_series_with_cache(
    conn: &mut Conn,
    config: &Value,
    lang: &str,
    hevy_catalog: Option<&[Value]>,
) -> CoreResult<Vec<Value>> {
    let mut resolved = Vec::new();
    let Some(series) = config.get("series").and_then(Value::as_array) else {
        return Ok(resolved);
    };
    let mut owned_catalog: Option<Vec<Value>> = None;
    for entry in series {
        let Some(metric_key) = entry.get("metric_key").and_then(Value::as_str) else {
            continue;
        };
        let Some(field) = chart_registry::get(metric_key) else {
            continue;
        };
        let param = entry
            .get("param")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        let points = series_for(conn, field.key, param).await?;
        let unit = unit_for(conn, field, param).await?;
        let explicit_label = entry
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let label = match explicit_label {
            Some(label) => label.to_string(),
            None => {
                let catalog_ref = match (field.param_kind, hevy_catalog) {
                    (ParamKind::HevyExercise, Some(cached)) => Some(cached),
                    (ParamKind::HevyExercise, None) => {
                        if owned_catalog.is_none() {
                            owned_catalog = Some(hevy_service::exercise_catalog(conn).await?);
                        }
                        owned_catalog.as_deref()
                    }
                    _ => None,
                };
                auto_label(conn, field, param, lang, catalog_ref).await?
            }
        };
        let color_slot = entry.get("color_slot").and_then(Value::as_i64).unwrap_or(0);
        resolved.push(json!({
            "label": label,
            "unit": unit,
            "color_slot": color_slot,
            "points": points,
        }));
    }
    Ok(resolved)
}

/// Validate an unknown metric key eagerly for callers that only need the error
/// shape (mirrors Python's `KeyError`).
pub fn require_metric(metric_key: &str) -> Result<&'static MetricField, ChartConfigError> {
    chart_registry::get(metric_key)
        .ok_or_else(|| ChartConfigError(format!("unknown metric_key '{metric_key}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_aggregate_of_integer_column_is_cast_to_double_precision() {
        let field = chart_registry::get("garmin.steps").expect("garmin.steps metric");
        let pg = simple_series_sql(true, field).expect("pg sql");
        assert!(
            pg.contains("CAST(AVG(\"steps\") AS DOUBLE PRECISION)"),
            "sql: {pg}"
        );
        assert!(pg.contains("FROM \"garmin_daily\""), "sql: {pg}");
        let sqlite = simple_series_sql(false, field).expect("sqlite sql");
        assert!(sqlite.contains("AVG(\"steps\")"), "sql: {sqlite}");
        assert!(sqlite.contains("FROM \"garmin_daily\""), "sql: {sqlite}");
        assert!(!sqlite.contains("CAST"), "sql: {sqlite}");
    }

    #[test]
    fn simple_series_sql_rejects_parametrized_metric() {
        let field = chart_registry::get("labs.marker").expect("labs.marker metric");
        assert!(simple_series_sql(false, field).is_err());
    }
}
