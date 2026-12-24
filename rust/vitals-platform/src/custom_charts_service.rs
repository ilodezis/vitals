//! Custom chart builder — saved configurations.
//!
//! Storage: one `app_settings` row, `key='custom_charts'`, `value` a JSON array
//! of chart configs. Redis (`settings:custom_charts`) is a read-through cache;
//! the DB is the source of truth. `sanitize()` never raises, projecting
//! arbitrary stored data onto a clean shape so a corrupt row degrades to an
//! empty list instead of a 500.

use std::fmt;

use serde_json::{json, Map, Value};
use vitals_core::db::Conn;
use vitals_core::{CoreError, CoreResult};
use vitals_runtime::RedisHandle;

use crate::chart_registry;
use crate::util::{self, json_truthy};

pub const SETTINGS_KEY: &str = "custom_charts";
pub const REDIS_KEY: &str = "settings:custom_charts";
pub const REDIS_TTL: u64 = 300;

pub const MAX_SERIES_PER_CHART: usize = 8; // matches the 8-slot categorical palette
pub const MAX_CHARTS: usize = 50;

/// Raised when a chart config fails validation (unknown metric, missing param,
/// bad name/series count). Routers map this to a 4xx redirect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartConfigError(pub String);

impl fmt::Display for ChartConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChartConfigError {}

impl From<ChartConfigError> for CoreError {
    fn from(err: ChartConfigError) -> Self {
        CoreError::Validation(err.0)
    }
}

fn value_or_null(obj: &Map<String, Value>, key: &str) -> Value {
    obj.get(key).cloned().unwrap_or(Value::Null)
}

fn sanitize_series(raw: &Value) -> Vec<Value> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, item) in items.iter().take(MAX_SERIES_PER_CHART).enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let metric_key = obj.get("metric_key").cloned().unwrap_or(Value::Null);
        if !json_truthy(&metric_key) {
            continue;
        }
        let color_slot = match obj.get("color_slot") {
            Some(Value::Number(n)) if n.as_i64().is_some() => Value::from(n.as_i64().unwrap_or(0)),
            _ => Value::from(i as i64),
        };
        out.push(json!({
            "domain": value_or_null(obj, "domain"),
            "metric_key": metric_key,
            "param": value_or_null(obj, "param"),
            "label": value_or_null(obj, "label"),
            "color_slot": color_slot,
        }));
    }
    out
}

/// Project arbitrary stored data onto a clean list of chart configs.
///
/// Drops entries missing id/name/series, caps series-per-chart and
/// charts-per-list. Unknown `metric_key` values are KEPT here (only resolution
/// at read time drops them) so a disabled module's charts still list.
pub fn sanitize(raw: &Value) -> Vec<Value> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items.iter().take(MAX_CHARTS) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let chart_id = obj.get("id").cloned().unwrap_or(Value::Null);
        let name = obj.get("name").cloned().unwrap_or(Value::Null);
        if !json_truthy(&chart_id) || !json_truthy(&name) {
            continue;
        }
        let series = sanitize_series(obj.get("series").unwrap_or(&Value::Null));
        if series.is_empty() {
            continue;
        }
        out.push(json!({
            "id": chart_id.as_str().map(str::to_string).unwrap_or_else(|| chart_id.to_string()),
            "name": name.as_str().map(str::to_string).unwrap_or_else(|| name.to_string()),
            "normalize": obj.get("normalize").map(json_truthy).unwrap_or(false),
            "series": series,
        }));
    }
    out
}

/// Write-through the resolved list into Redis. Best-effort (logged on fail).
pub async fn prime_cache(redis: Option<&RedisHandle>, charts: &[Value]) {
    let Some(redis) = redis else { return };
    let payload = Value::Array(charts.to_vec()).to_string();
    if !redis.set_ex(REDIS_KEY, &payload, REDIS_TTL).await {
        tracing::warn!("custom_charts: Redis prime failed");
    }
}

/// Drop the cached chart list from Redis so the next read reloads committed DB state.
pub async fn invalidate_cache(redis: Option<&RedisHandle>) {
    let Some(redis) = redis else { return };
    redis.del(REDIS_KEY).await;
}

/// Resolve the saved chart list. Never raises — falls back to `[]`.
///
/// Order: Redis cache → DB (`app_settings`) → `[]`.
pub async fn list_charts(conn: &mut Conn, redis: Option<&RedisHandle>) -> Vec<Value> {
    if let Some(redis) = redis {
        if let Some(cached) = redis.get(REDIS_KEY).await {
            if !cached.is_empty() {
                match serde_json::from_str::<Value>(&cached) {
                    Ok(value) => return sanitize(&value),
                    Err(e) => tracing::warn!(
                        "custom_charts: Redis read failed ({e}); falling through to DB"
                    ),
                }
            }
        }
    }

    match util::read_setting(conn, SETTINGS_KEY).await {
        Ok(Some(value)) => {
            if value.is_array() {
                let charts = sanitize(&value);
                prime_cache(redis, &charts).await;
                return charts;
            }
            tracing::warn!(
                "custom_charts: app_settings[{}] is not an array; using []",
                SETTINGS_KEY
            );
            return Vec::new();
        }
        Ok(None) => {
            tracing::debug!("custom_charts: no app_settings row; using []");
        }
        Err(e) => {
            tracing::warn!("custom_charts: DB read failed; using []: {e}");
        }
    }
    Vec::new()
}

pub async fn get_chart(
    conn: &mut Conn,
    chart_id: &str,
    redis: Option<&RedisHandle>,
) -> Option<Value> {
    list_charts(conn, redis)
        .await
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(chart_id))
}

fn validate_series(series: &[Value]) -> Result<(), ChartConfigError> {
    if series.is_empty() {
        return Err(ChartConfigError(
            "a chart needs at least one series".to_string(),
        ));
    }
    if series.len() > MAX_SERIES_PER_CHART {
        return Err(ChartConfigError(format!(
            "a chart can have at most {MAX_SERIES_PER_CHART} series"
        )));
    }
    for s in series {
        let Some(obj) = s.as_object() else {
            return Err(ChartConfigError(
                "every series needs a metric_key".to_string(),
            ));
        };
        let Some(metric_key) = obj.get("metric_key").and_then(Value::as_str) else {
            return Err(ChartConfigError(
                "every series needs a metric_key".to_string(),
            ));
        };
        if metric_key.is_empty() {
            return Err(ChartConfigError(
                "every series needs a metric_key".to_string(),
            ));
        }
        let Some(field) = chart_registry::get(metric_key) else {
            return Err(ChartConfigError(format!(
                "unknown metric_key '{metric_key}'"
            )));
        };
        let has_param = obj.get("param").map(json_truthy).unwrap_or(false);
        if field.param_kind != chart_registry::ParamKind::None && !has_param {
            return Err(ChartConfigError(format!(
                "metric '{metric_key}' requires a param"
            )));
        }
        if field.param_kind == chart_registry::ParamKind::None && has_param {
            return Err(ChartConfigError(format!(
                "metric '{metric_key}' does not take a param"
            )));
        }
    }
    Ok(())
}

/// Validate and append a new chart config. The caller commits.
///
/// Returns `CoreError::Validation` on validation failure — nothing is persisted
/// in that case — and `CoreError::Db` on database errors.
pub async fn create_chart(
    conn: &mut Conn,
    name: &str,
    series: &[Value],
    normalize: bool,
    redis: Option<&RedisHandle>,
) -> CoreResult<Value> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(ChartConfigError("chart name is required".to_string()).into());
    }
    if name.chars().count() > 80 {
        return Err(
            ChartConfigError("chart name must be at most 80 characters".to_string()).into(),
        );
    }
    validate_series(series)?;

    let existing = util::read_setting_for_update(conn, SETTINGS_KEY).await?;
    let current = existing.as_ref().map(sanitize).unwrap_or_default();
    if current.len() >= MAX_CHARTS {
        return Err(
            ChartConfigError(format!("at most {MAX_CHARTS} custom charts are allowed")).into(),
        );
    }

    let series_out: Vec<Value> = series
        .iter()
        .take(MAX_SERIES_PER_CHART)
        .enumerate()
        .map(|(idx, s)| {
            let obj = s.as_object();
            json!({
                "domain": obj.and_then(|o| o.get("domain")).cloned().unwrap_or(Value::Null),
                "metric_key": obj.and_then(|o| o.get("metric_key")).cloned().unwrap_or(Value::Null),
                "param": obj.and_then(|o| o.get("param")).cloned().unwrap_or(Value::Null),
                "label": obj.and_then(|o| o.get("label")).cloned().unwrap_or(Value::Null),
                "color_slot": idx as i64,
            })
        })
        .collect();

    let new_chart = json!({
        "id": uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect::<String>(),
        "name": name,
        "normalize": normalize,
        "series": series_out,
    });

    let mut updated = current;
    updated.push(new_chart.clone());
    util::write_setting(conn, SETTINGS_KEY, &Value::Array(updated)).await?;
    // Caller owns the transaction commit: invalidate rather than priming
    // uncommitted state into Redis.
    invalidate_cache(redis).await;
    Ok(new_chart)
}

/// Remove one chart by id. Returns `false` if it wasn't found.
pub async fn delete_chart(
    conn: &mut Conn,
    chart_id: &str,
    redis: Option<&RedisHandle>,
) -> CoreResult<bool> {
    let Some(existing) = util::read_setting_for_update(conn, SETTINGS_KEY).await? else {
        return Ok(false);
    };
    let current = sanitize(&existing);
    let remaining: Vec<Value> = current
        .iter()
        .filter(|c| c.get("id").and_then(Value::as_str) != Some(chart_id))
        .cloned()
        .collect();
    if remaining.len() == current.len() {
        return Ok(false);
    }
    util::write_setting(conn, SETTINGS_KEY, &Value::Array(remaining)).await?;
    invalidate_cache(redis).await;
    Ok(true)
}
