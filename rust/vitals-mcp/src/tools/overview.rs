//! MCP tool handlers for `overview` (ported from `web/routers/mcp/overview.py`).

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::errors::CoreError;
use vitals_core::timeutils::{format_iso_dt, parse_datetime, today_local};
use vitals_platform::chart_data_service;
use vitals_platform::chart_registry;
use vitals_platform::data_portability_service;
use vitals_runtime::AppState;
use vitals_settings::{language_service, modules_service};

use super::common::{
    describe_value, error_value, opt_f64, opt_i64, opt_str_list, parse_date, round_dec,
};
use super::{core_error_outcome, ToolOutcome};

pub const EXPORT_DEFAULT_DAYS: i64 = 90;
const DEFAULT_SNAPSHOT_SECTIONS: &[&str] =
    &["weight", "garmin", "nutrition", "hevy", "alerts", "glp1"];
const ALL_OPTIONAL_SNAPSHOT_SECTIONS: &[&str] = &[
    "labs",
    "medical",
    "body_comp",
    "genetics",
    "supplements",
    "skincare",
    "hrt",
    "signals",
    "milestones",
    "timeline",
    "environment",
];

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(|s| s.to_string())
}

fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

async fn handle_get_full_snapshot(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let parsed_date = match parse_date(args.get("on_date"), None, "on_date") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let period_days = match opt_i64(args, "period_days") {
        Ok(v) => v.unwrap_or(7),
        Err(e) => return e,
    };
    let sections = match opt_str_list(args, "sections") {
        Ok(v) => v,
        Err(e) => return e,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let mut ctx = match vitals_proactive::digest_service::assemble_context(
        &mut conn,
        parsed_date,
        period_days,
        vitals_proactive::digest_service::REPORT_MODE_CLOSED,
        None,
        vitals_proactive::digest_service::MAX_PERIOD_DAYS,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };

    if let Value::Object(map) = &mut ctx {
        if let Some(sections) = sections {
            let sec_set: BTreeSet<String> = sections.into_iter().collect();
            if !sec_set.contains("all") {
                for key in ALL_OPTIONAL_SNAPSHOT_SECTIONS
                    .iter()
                    .chain(DEFAULT_SNAPSHOT_SECTIONS.iter())
                {
                    if !sec_set.contains(*key) && map.contains_key(*key) {
                        map.insert((*key).to_string(), Value::Null);
                    }
                }
            }
        } else {
            for key in ALL_OPTIONAL_SNAPSHOT_SECTIONS {
                if map.contains_key(*key) {
                    map.insert((*key).to_string(), Value::Null);
                }
            }
        }
    }
    ToolOutcome::Value(ctx)
}

fn lcs_ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    for ca in &a {
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = if ca == cb {
                prev[j] + 1
            } else {
                prev[j + 1].max(cur[j])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
        cur.fill(0);
    }
    let m = prev[b.len()];
    2.0 * m as f64 / (a.len() + b.len()) as f64
}

fn close_matches(word: &str, options: &[String]) -> Vec<String> {
    let mut scored: Vec<(f64, String)> = options
        .iter()
        .filter_map(|opt| {
            let score = lcs_ratio(word, opt);
            if score >= 0.4 {
                Some((score, opt.clone()))
            } else {
                None
            }
        })
        .collect();
    // Stable descending by score; ties keep alphabetical option order.
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().take(3).map(|(_, s)| s).collect()
}

async fn handle_get_trend(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let metric_key = arg_str(args, "metric_key").unwrap_or_default();
    let param = arg_str(args, "param").filter(|p| !p.is_empty());
    let target = match opt_f64(args, "target") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let rolling_window_days = match opt_i64(args, "rolling_window_days") {
        Ok(v) => v.unwrap_or(7),
        Err(e) => return e,
    };
    let fit_window_days: Option<i64> = match args.get("fit_window_days") {
        None => Some(vitals_weight::weight_service::TREND_WINDOW_DAYS),
        Some(Value::Null) => None,
        Some(_) => match opt_i64(args, "fit_window_days") {
            Ok(Some(i)) => Some(i),
            Ok(None) => None,
            Err(e) => return e,
        },
    };
    let exclude_noise = arg_bool(args, "exclude_noise", true);

    let Some(field) = chart_registry::get(&metric_key) else {
        let mut available: Vec<String> = chart_registry::REGISTRY
            .iter()
            .map(|m| m.key.to_string())
            .collect();
        available.sort();
        let matches = close_matches(&metric_key, &available);
        let hint = if matches.is_empty() {
            String::new()
        } else {
            format!(" Did you mean: {}?", matches.join(", "))
        };
        return ToolOutcome::Value(json!({
            "error": format!("Unknown metric '{metric_key}'.{hint}"),
            "available_metrics": available,
        }));
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let raw = match chart_data_service::series_for(&mut conn, &metric_key, param.as_deref()).await {
        Ok(rows) => rows,
        Err(e) => return core_error_outcome(e),
    };
    let mut points: Vec<(Date, f64)> = Vec::new();
    for p in &raw {
        let date_s = p.get("date").and_then(Value::as_str).unwrap_or_default();
        let value = p.get("value").and_then(Value::as_f64);
        if let (Ok(d), Some(v)) = (Date::strptime("%Y-%m-%d", date_s), value) {
            points.push((d, v));
        }
    }

    let mut noise_applied = false;
    if exclude_noise && field.domain == "weight" {
        let markers = match vitals_weight::weight_service::list_noise_markers(&mut conn).await {
            Ok(m) => m,
            Err(e) => return core_error_outcome(e),
        };
        let ranges: Vec<(Date, Option<Date>)> =
            markers.iter().map(|m| (m.start_date, m.end_date)).collect();
        if !ranges.is_empty() {
            points = vitals_core::analytics::exclude_ranges(&points, &ranges);
            noise_applied = true;
        }
    }
    points.sort_by_key(|p| p.0);
    if points.is_empty() {
        return ToolOutcome::Value(json!({
            "metric_key": metric_key,
            "param": param,
            "unit": field.unit,
            "points": 0,
        }));
    }

    let summary = match vitals_core::analytics::trend_summary(
        &points,
        fit_window_days,
        rolling_window_days,
        target,
        field.domain != "weight",
    ) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return ToolOutcome::Value(json!({
                "metric_key": metric_key,
                "param": param,
                "unit": field.unit,
                "points": 0,
            }))
        }
        Err(e) => return core_error_outcome(e),
    };
    let (rolling_date, rolling_val) = summary.rolling_last;
    let mut result = Map::new();
    result.insert("metric_key".to_string(), json!(metric_key));
    result.insert(
        "param".to_string(),
        param.clone().map(Value::String).unwrap_or(Value::Null),
    );
    result.insert(
        "unit".to_string(),
        field
            .unit
            .map(|u| Value::String(u.to_string()))
            .unwrap_or(Value::Null),
    );
    result.insert("points".to_string(), json!(points.len()));
    result.insert(
        "first".to_string(),
        json!({
            "date": points[0].0.strftime("%Y-%m-%d").to_string(),
            "value": points[0].1,
        }),
    );
    result.insert(
        "last".to_string(),
        json!({
            "date": points[points.len() - 1].0.strftime("%Y-%m-%d").to_string(),
            "value": points[points.len() - 1].1,
        }),
    );
    result.insert(
        "rolling_mean".to_string(),
        json!({
            "window_days": rolling_window_days,
            "last": {
                "date": rolling_date.strftime("%Y-%m-%d").to_string(),
                "value": rolling_val,
            },
        }),
    );
    result.insert(
        "trend".to_string(),
        match summary.trend {
            None => Value::Null,
            Some(trend) => json!({
                "slope_per_day": round_dec(trend.slope_per_day, 5),
                "slope_per_week": round_dec(trend.slope_per_week(), 4),
                "n": trend.n,
                "fit_window_days": fit_window_days,
            }),
        },
    );
    result.insert("noise_excluded".to_string(), json!(noise_applied));
    if let Some(target_value) = target {
        result.insert(
            "projection".to_string(),
            json!({
                "target": target_value,
                "projected_from": round_dec(rolling_val, 3),
                "date": summary
                    .projection_date
                    .map(|d| Value::String(d.strftime("%Y-%m-%d").to_string()))
                    .unwrap_or(Value::Null),
            }),
        );
    }
    ToolOutcome::Value(Value::Object(result))
}

fn clean_today_for_mcp(mut data: Value) -> Value {
    let Some(map) = data.as_object_mut() else {
        return data;
    };
    if let Some(Value::Array(figures)) = map.get("figures").cloned() {
        let mut cleaned_figures = Vec::new();
        for f in figures {
            let Some(obj) = f.as_object() else {
                cleaned_figures.push(f);
                continue;
            };
            let mut c = Map::new();
            for (k, v) in obj {
                if k == "value" || (!v.is_null() && v.as_str() != Some("")) {
                    c.insert(k.clone(), v.clone());
                }
            }
            if c.get("key").and_then(Value::as_str) == Some("weight")
                && c.get("trend").map(|v| !v.is_null()).unwrap_or(false)
            {
                c.insert(
                    "trend_unit".to_string(),
                    Value::String("kg/week".to_string()),
                );
            }
            cleaned_figures.push(Value::Object(c));
        }
        map.insert("figures".to_string(), Value::Array(cleaned_figures));
    }
    if let Some(Value::Array(feed)) = map.get("feed").cloned() {
        let mut cleaned_feed = Vec::new();
        for item in feed {
            let Some(obj) = item.as_object() else {
                cleaned_feed.push(item);
                continue;
            };
            let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
            let text_empty = obj
                .get("text")
                .and_then(Value::as_str)
                .map(|s| s.is_empty())
                .unwrap_or(true);
            let value_null = obj.get("value").map(Value::is_null).unwrap_or(true);
            if kind == "brief" && text_empty && value_null {
                continue;
            }
            let mut c = Map::new();
            for (k, v) in obj {
                if !v.is_null() && (k == "value" || v.as_str() != Some("")) {
                    c.insert(k.clone(), v.clone());
                }
            }
            cleaned_feed.push(Value::Object(c));
        }
        map.insert("feed".to_string(), Value::Array(cleaned_feed));
    }
    data
}

async fn max_updated_at(conn: &mut Conn, table: &str) -> Result<Option<String>, CoreError> {
    let sql = format!("SELECT MAX(updated_at) AS m FROM {table}");
    let Some(row) = conn.query_one(&sql, vec![]).await? else {
        return Ok(None);
    };
    let Some(raw) = row.opt_str("m") else {
        return Ok(None);
    };
    Ok(parse_datetime(&raw).map(|dt| format_iso_dt(dt, true, true)))
}

async fn handle_get_today(state: &Arc<AppState>) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let _lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let data = match vitals_platform::today_service::collect(
        &mut conn,
        Some(&enabled),
        true,
        Some(&state.redis),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    let mut data = clean_today_for_mcp(data);

    let sync_rows: Vec<Value> = data
        .get("sync")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut enriched = Vec::with_capacity(sync_rows.len());
    for s in sync_rows {
        let source = s
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let date_val = s.get("date").cloned().unwrap_or(Value::Null);
        let d_iso = match &date_val {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let mut last_sync: Option<String> = None;
        let key = format!("sync:last_success:{}", source.to_lowercase());
        if let Some(raw_ts) = state.redis.get(&key).await {
            let parsed = raw_ts
                .trim()
                .parse::<i64>()
                .ok()
                .or_else(|| raw_ts.trim().parse::<f64>().ok().map(|f| f as i64));
            if let Some(secs) = parsed {
                if let Ok(ts) = Timestamp::from_second(secs) {
                    last_sync = Some(format_iso_dt(TimeZone::UTC.to_datetime(ts), true, true));
                }
            }
        }
        if last_sync.is_none() {
            if source == "Garmin" {
                last_sync = match max_updated_at(&mut conn, "garmin_daily").await {
                    Ok(v) => v,
                    Err(e) => return super::core_error_outcome(e),
                };
            } else if source == "Hevy" {
                last_sync = match max_updated_at(&mut conn, "hevy_workouts").await {
                    Ok(v) => v,
                    Err(e) => return super::core_error_outcome(e),
                };
            }
        }
        enriched.push(json!({
            "source": source,
            "date": date_val,
            "last_data_date": d_iso,
            "last_sync_at": last_sync,
        }));
    }
    if let Some(map) = data.as_object_mut() {
        map.insert("sync".to_string(), Value::Array(enriched));
    }
    ToolOutcome::Value(data)
}

async fn get_data_overview(conn: &mut Conn) -> Result<Value, CoreError> {
    const DATED: &[(&str, &str, &str)] = &[
        ("weight", "weight_logs", "date"),
        ("measurements", "body_measurements", "date"),
        ("body_scans", "body_scans", "date"),
        ("glp1_injections", "glp1_injections", "date"),
        ("side_effects", "glp1_side_effects", "date"),
        ("garmin_daily", "garmin_daily", "date"),
        ("garmin_activities", "garmin_activities", "date"),
        ("garmin_intraday", "garmin_intraday", "date"),
        ("workouts", "hevy_workouts", "date"),
        ("labs", "lab_results", "date"),
        ("medical_records", "medical_records", "date"),
        ("nutrition", "meal_logs", "date"),
        ("skincare_checks", "skincare_checks", "date"),
        ("skincare_logs", "skincare_logs", "date"),
        ("skincare_observations", "skincare_observations", "date"),
        ("skincare_photos", "skincare_photos", "date"),
        ("progress_photos", "progress_photos", "date"),
        ("weekly_digests", "weekly_digests", "date"),
        ("timeline", "annotations", "date"),
        ("noise_markers", "noise_markers", "start_date"),
        ("signals", "signals", "date"),
        ("day_context", "day_context", "date"),
        ("hrt_doses", "hrt_doses", "date"),
        ("hrt_side_effects", "hrt_side_effects", "date"),
        ("hrt_cycles", "hrt_cycles", "start_date"),
        ("environment_samples", "environment_samples", "date"),
        ("environment_hourly", "environment_hourly", "date"),
    ];
    const COUNT_ONLY: &[(&str, &str)] = &[
        ("supplements", "supplements"),
        ("skincare_products", "skincare_products"),
        ("genetics", "genetic_variants"),
        ("milestones", "milestones"),
        ("dose_phases", "glp1_dose_phases"),
    ];

    let mut overview = Map::new();
    for (name, table, date_col) in DATED {
        let mut sql = format!(
            "SELECT COUNT(*) AS c, MIN({date_col}) AS mn, MAX({date_col}) AS mx, MAX(updated_at) AS mu FROM {table}"
        );
        if *name == "weekly_digests" {
            sql.push_str(" WHERE kind = 'weekly'");
        }
        if *name == "environment_samples" && !conn.is_postgres() {
            sql="SELECT SUM(c) AS c,MIN(mn) AS mn,MAX(mx) AS mx,MAX(mu) AS mu FROM (SELECT COUNT(*) c,MIN(date) mn,MAX(date) mx,MAX(updated_at) mu FROM environment_samples UNION ALL SELECT SUM(sample_count),MIN(date),MAX(date),MAX(updated_at) FROM environment_archive)".into();
        }
        let row = conn.query_one(&sql, vec![]).await?;
        let count = row.as_ref().and_then(|r| r.int("c")).unwrap_or(0);
        let earliest = row.as_ref().and_then(|r| r.opt_str("mn"));
        let latest = row.as_ref().and_then(|r| r.opt_str("mx"));
        let last_updated = row
            .as_ref()
            .and_then(|r| r.opt_str("mu"))
            .and_then(|raw| parse_datetime(&raw))
            .map(|dt| format_iso_dt(dt, true, true));
        overview.insert(
            (*name).to_string(),
            json!({
                "count": count,
                "earliest": earliest,
                "latest": latest,
                "last_updated": last_updated,
            }),
        );
    }
    for (name, table) in COUNT_ONLY {
        let row = conn
            .query_one(&format!("SELECT COUNT(*) AS c FROM {table}"), vec![])
            .await?;
        let count = row.as_ref().and_then(|r| r.int("c")).unwrap_or(0);
        overview.insert((*name).to_string(), json!({"count": count}));
    }
    Ok(Value::Object(overview))
}

async fn export_everything(
    state: &Arc<AppState>,
    domains: Option<Vec<String>>,
    since: Option<&Value>,
    until: Option<&Value>,
) -> ToolOutcome {
    let end = match parse_date(until, None, "until") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let anchor = end.unwrap_or_else(today_local);
    let default_since = anchor - EXPORT_DEFAULT_DAYS.days();
    let cutoff = match parse_date(since, Some(default_since), "since") {
        Ok(Some(d)) => d,
        Ok(None) => default_since,
        Err(e) => return e,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    match data_portability_service::export_llm(&mut conn, domains.as_deref(), Some(cutoff), end)
        .await
    {
        Ok(v) => ToolOutcome::Value(v),
        Err(e) => core_error_outcome(e),
    }
}

async fn handle_export_data(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let mode = arg_str(args, "mode").unwrap_or_else(|| "overview".to_string());
    if mode != "overview" && mode != "export" {
        return error_value(format!(
            "unknown mode {} — use one of: overview, export",
            describe_value(&Value::String(mode))
        ));
    }
    let given: Vec<String> = ["domains", "since", "until"]
        .iter()
        .filter(|k| !matches!(args.get(**k), None | Some(Value::Null)))
        .map(|k| (*k).to_string())
        .collect();
    if mode == "overview" {
        if !given.is_empty() {
            let mut sorted = given;
            sorted.sort();
            return error_value(format!(
                "export_data(mode='overview') does not take: {}",
                sorted.join(", ")
            ));
        }
        let mut conn = match state.db.acquire().await {
            Ok(c) => c,
            Err(e) => return core_error_outcome(e),
        };
        return match get_data_overview(&mut conn).await {
            Ok(v) => ToolOutcome::Value(v),
            Err(e) => core_error_outcome(e),
        };
    }
    let domains = match opt_str_list(args, "domains") {
        Ok(v) => v,
        Err(e) => return e,
    };
    export_everything(state, domains, args.get("since"), args.get("until")).await
}

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    Some(match name {
        "get_full_snapshot" => handle_get_full_snapshot(args, state).await,
        "get_trend" => handle_get_trend(args, state).await,
        "get_today" => handle_get_today(state).await,
        "export_data" => handle_export_data(args, state).await,
        _ => return None,
    })
}
