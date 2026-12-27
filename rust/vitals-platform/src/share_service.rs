//! Doctor reports — build a frozen document and publish it behind a password.
//!
//! Ported from `vitals/services/share_service.py`. Three properties do the
//! work: the snapshot is frozen, a disabled module never reaches the document,
//! and the report's period and the link's lifetime are independent clocks.

use std::collections::HashMap;

use base64::Engine;
use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use rand::RngExt;
use serde_json::{json, Map, Value};
use vitals_core::config::CoreConfig;
use vitals_core::db::Db;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::i18n;
use vitals_core::timeutils::{db_now, now_local, today_local};
use vitals_core::{params, CoreError, CoreResult};
use vitals_settings::modules_service::{self, EnabledModules};
use vitals_therapy::{glp1_service, hrt_service};
use vitals_weight::{body_scan_service, weight_service};

use crate::util;

pub const SNAPSHOT_VERSION: i64 = 1;

/// Which module switch gates each selectable domain. A domain missing from this
/// map cannot be published at all — the map, not the form, is the gate.
pub const DOMAIN_MODULE: &[(&str, &str)] = &[
    ("weight", "weight"),
    ("body_comp", "body_comp"),
    ("labs", "labs"),
    ("medical", "labs"),
    ("glp1", "glp1"),
    ("hrt", "hrt"),
    ("supplements", "supplements"),
    ("garmin", "garmin"),
    ("workouts", "hevy"),
    ("nutrition", "nutrition"),
    ("skincare", "skincare"),
    ("genetics", "genetics"),
    ("signals", "signals"),
];

/// Render order of the document's sections.
pub const DOMAIN_ORDER: &[&str] = &[
    "weight",
    "body_comp",
    "labs",
    "medical",
    "glp1",
    "hrt",
    "supplements",
    "garmin",
    "workouts",
    "nutrition",
    "skincare",
    "genetics",
    "signals",
];

/// Built-in presets — constants, not a table.
pub const PRESETS: &[(&str, &[&str], bool)] = &[
    (
        "full",
        &[
            "weight",
            "body_comp",
            "labs",
            "medical",
            "glp1",
            "hrt",
            "supplements",
            "garmin",
            "workouts",
            "nutrition",
            "skincare",
            "genetics",
            "signals",
        ],
        false,
    ),
    (
        "labs_meds",
        &["labs", "medical", "glp1", "hrt", "supplements"],
        false,
    ),
    (
        "endocrinologist",
        &[
            "labs",
            "medical",
            "glp1",
            "hrt",
            "weight",
            "body_comp",
            "supplements",
            "nutrition",
        ],
        false,
    ),
    (
        "gp",
        &[
            "labs",
            "medical",
            "glp1",
            "hrt",
            "supplements",
            "weight",
            "signals",
        ],
        true,
    ),
    (
        "dermatologist",
        &[
            "skincare",
            "labs",
            "medical",
            "hrt",
            "glp1",
            "supplements",
            "signals",
        ],
        false,
    ),
    (
        "sports",
        &[
            "garmin",
            "workouts",
            "weight",
            "body_comp",
            "labs",
            "medical",
            "nutrition",
        ],
        false,
    ),
];

pub const PERIOD_CHOICES: &[i64] = &[30, 90, 180];
pub const EXPIRY_CHOICES: &[i64] = &[7, 30, 90];
pub const DEFAULT_EXPIRY_DAYS: i64 = 30;

/// Password shown once, then only its hash exists.
pub const PASSWORD_ALPHABET: &str = "abcdefghijkmnpqrstuvwxyz23456789";
pub const PASSWORD_LENGTH: usize = 12;

pub fn generate_password() -> String {
    let mut rng = rand::rng();
    let chars: Vec<char> = PASSWORD_ALPHABET.chars().collect();
    (0..PASSWORD_LENGTH)
        .map(|_| chars[rng.random_range(0..chars.len())])
        .collect()
}

fn module_for(domain: &str) -> Option<&'static str> {
    DOMAIN_MODULE
        .iter()
        .find(|(d, _)| *d == domain)
        .map(|(_, m)| *m)
}

/// Requested domains ∩ known domains ∩ switched-on modules, in render order.
pub fn resolve_domains(domains: &[String], enabled: Option<&EnabledModules>) -> Vec<String> {
    let wanted: Vec<&str> = domains.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for domain in DOMAIN_ORDER {
        if !wanted.contains(domain) {
            continue;
        }
        let Some(module) = module_for(domain) else {
            continue;
        };
        let on = enabled
            .and_then(|em| em.get(module))
            .copied()
            .unwrap_or_else(|| modules_service::CORE_KEYS.contains(&module));
        if on {
            out.push((*domain).to_string());
        }
    }
    out
}

/// Every domain the owner could tick right now, in render order.
pub fn available_domains(enabled: Option<&EnabledModules>) -> Vec<String> {
    let all: Vec<String> = DOMAIN_ORDER.iter().map(|d| (*d).to_string()).collect();
    resolve_domains(&all, enabled)
}

// ── Snapshot ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct SnapshotRequest {
    pub domains: Vec<String>,
    pub period_start: Date,
    pub period_end: Date,
    pub labs_flagged_only: bool,
    pub enabled: Option<EnabledModules>,
}

fn is_empty_object(value: &Value) -> bool {
    value.as_object().map(|o| o.is_empty()).unwrap_or(true)
}

fn date_in(value: &Value, start: Date, end: Date) -> bool {
    value
        .as_str()
        .and_then(vitals_core::timeutils::parse_date)
        .map(|d| start <= d && d <= end)
        .unwrap_or(false)
}

/// Assemble the document's data for one window. No DB writes.
pub async fn build_snapshot(conn: &mut Conn, req: &SnapshotRequest) -> CoreResult<Value> {
    let chosen = resolve_domains(&req.domains, req.enabled.as_ref());
    let (start, end) = clamp_window(req.period_start, req.period_end);
    let span_days = (i64::from((end - start).get_days()) + 1).max(1);
    let need_ctx = chosen.iter().any(|d| {
        matches!(
            d.as_str(),
            "garmin" | "workouts" | "nutrition" | "skincare" | "glp1" | "hrt"
        )
    });
    let (ctx, stats) = if need_ctx {
        let max_days = span_days.max(*PERIOD_CHOICES.iter().max().unwrap_or(&180));
        let mut requested_domains: Vec<&'static str> = Vec::new();
        for d in &chosen {
            match d.as_str() {
                "garmin" => requested_domains.push("garmin"),
                "workouts" => {
                    requested_domains.push("hevy");
                    requested_domains.push("garmin");
                }
                "nutrition" => requested_domains.push("nutrition"),
                "skincare" => requested_domains.push("skincare"),
                "glp1" => requested_domains.push("glp1"),
                "hrt" => requested_domains.push("hrt"),
                _ => {}
            }
        }
        let ctx = vitals_proactive::digest_service::assemble_context_for_domains(
            conn,
            Some(end),
            span_days,
            vitals_proactive::digest_service::REPORT_MODE_CLOSED,
            req.enabled.as_ref(),
            max_days,
            Some(&requested_domains),
        )
        .await?;
        let stats = ctx
            .get("period_stats")
            .cloned()
            .unwrap_or_else(|| json!({}));
        (ctx, stats)
    } else {
        (json!({}), json!({}))
    };
    let cfg = CoreConfig::load().unwrap_or_else(|_| CoreConfig::defaults());

    let mut blocks = Map::new();
    for domain in &chosen {
        let block = match domain.as_str() {
            "weight" => weight_block(conn, start, end).await?,
            "body_comp" => body_comp_block(conn, start, end).await?,
            "labs" => labs_block(conn, start, end, req.labs_flagged_only).await?,
            "medical" => medical_block(conn, start, end).await?,
            "glp1" => glp1_block(conn, &ctx, start, end).await?,
            "hrt" => hrt_block(conn, &ctx, start, end).await?,
            "supplements" => supplements_block(conn).await?,
            "garmin" => garmin_block(&stats),
            "workouts" => workouts_block(&ctx, &stats),
            "nutrition" => nutrition_block(&stats),
            "skincare" => skincare_block(&ctx, start, end),
            "genetics" => genetics_block(conn).await?,
            "signals" => signals_block(conn, start, end).await?,
            _ => Value::Null,
        };
        if !block.is_null() && !is_empty_object(&block) {
            blocks.insert(domain.clone(), block);
        }
    }

    let existing: Vec<String> = chosen
        .iter()
        .filter(|d| blocks.contains_key(d.as_str()))
        .cloned()
        .collect();

    Ok(json!({
        "version": SNAPSHOT_VERSION,
        "lang": i18n::current_lang(),
        "generated_at": util::datetime_iso_minutes(now_local()),
        "period": {
            "start": util::date_str(start),
            "end": util::date_str(end),
            "days": i64::from((end - start).get_days()) + 1,
        },
        "profile": {
            "age": cfg.user_age,
            "sex": cfg.sex,
            "height_cm": cfg.height_cm,
        },
        "domains": existing,
        "labs_flagged_only": req.labs_flagged_only,
        "blocks": Value::Object(blocks),
    }))
}

async fn weight_block(conn: &mut Conn, start: Date, end: Date) -> CoreResult<Value> {
    let series = weight_service::chart_series(conn, None, false, false, true, None).await?;
    let raw = series
        .get("raw")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let ma = series
        .get("trend_ma")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let in_window: Vec<&Value> = raw
        .iter()
        .filter(|p| date_in(p.get("date").unwrap_or(&Value::Null), start, end))
        .collect();
    let ma_window: Vec<&Value> = ma
        .iter()
        .filter(|p| date_in(p.get("date").unwrap_or(&Value::Null), start, end))
        .collect();
    let Some(first) = in_window.first() else {
        return Ok(json!({}));
    };
    let last = in_window.last().unwrap_or(first);
    let first_kg = util::as_f64(first.get("weight_kg")).unwrap_or(0.0);
    let last_kg = util::as_f64(last.get("weight_kg")).unwrap_or(0.0);
    Ok(json!({
        "first": {
            "date": first.get("date").cloned().unwrap_or(Value::Null),
            "kg": first_kg,
        },
        "last": {
            "date": last.get("date").cloned().unwrap_or(Value::Null),
            "kg": last_kg,
        },
        "delta_kg": util::round_to(last_kg - first_kg, 1),
        "readings": in_window.len(),
        "points": in_window
            .iter()
            .map(|p| json!([p.get("date").cloned().unwrap_or(Value::Null), p.get("weight_kg").cloned().unwrap_or(Value::Null)]))
            .collect::<Vec<_>>(),
        "ma": ma_window
            .iter()
            .map(|p| json!([p.get("date").cloned().unwrap_or(Value::Null), p.get("weight_kg").cloned().unwrap_or(Value::Null)]))
            .collect::<Vec<_>>(),
    }))
}

async fn body_comp_block(conn: &mut Conn, start: Date, end: Date) -> CoreResult<Value> {
    let lang = i18n::current_lang();
    let scans = body_scan_service::list_scans(conn, Some(start), Some(end)).await?;
    let mut rows: Vec<Value> = Vec::new();
    for scan in scans {
        let mut metrics: Vec<Value> = Vec::new();
        for metric in &scan.metrics {
            let Some(spec) = vitals_core::body_metrics::metric_def(&metric.metric_key) else {
                continue;
            };
            if !spec.headline {
                continue;
            }
            let label = vitals_core::body_metrics::display_name(&metric.metric_key, &lang)
                .map(str::to_string)
                .unwrap_or_else(|| metric.metric_key.clone());
            metrics.push(json!({
                "label": label,
                "value": metric.value,
                "unit": spec.unit.map(str::to_string).or_else(|| metric.unit.clone()),
            }));
        }
        if !metrics.is_empty() {
            rows.push(json!({
                "date": util::date_str(scan.date),
                "device": scan.device,
                "metrics": metrics,
            }));
        }
    }
    if rows.is_empty() {
        Ok(json!({}))
    } else {
        Ok(json!({"scans": rows}))
    }
}

async fn labs_block(
    conn: &mut Conn,
    start: Date,
    end: Date,
    flagged_only: bool,
) -> CoreResult<Value> {
    let raw_rows = conn
        .query_all(
            "SELECT * FROM lab_results WHERE date <= ? ORDER BY date DESC, id DESC",
            params![end],
        )
        .await?;
    let mut rows = Vec::with_capacity(raw_rows.len());
    for row in &raw_rows {
        rows.push(vitals_labs::models::lab_result_from_row(row)?);
    }
    let mut order: Vec<String> = Vec::new();
    let mut by_marker: HashMap<String, Vec<vitals_labs::models::LabResult>> = HashMap::new();
    for row in rows {
        if !by_marker.contains_key(&row.marker) {
            order.push(row.marker.clone());
        }
        by_marker.entry(row.marker.clone()).or_default().push(row);
    }
    let catalog: HashMap<String, vitals_labs::models::LabMarker> =
        vitals_labs::labs_service::list_markers(conn)
            .await?
            .into_iter()
            .map(|m| (m.name.clone(), m))
            .collect();

    let mut markers: Vec<Value> = Vec::new();
    for marker in order {
        let Some(history) = by_marker.get(&marker) else {
            continue;
        };
        let Some(current) = history.iter().find(|r| r.date >= start) else {
            continue;
        };
        let catalog_row = catalog.get(&marker);
        let flag = vitals_labs::labs_service::effective_flag(current, catalog_row);
        let (ref_low, ref_high) = vitals_labs::labs_service::effective_range(current, catalog_row);
        if flagged_only && !vitals_labs::labs_service::is_out_of_range(flag.as_deref()) {
            continue;
        }
        let earlier: Vec<&vitals_labs::models::LabResult> = history
            .iter()
            .filter(|r| r.date < current.date)
            .take(2)
            .collect();
        let mut history_out: Vec<Value> = earlier
            .iter()
            .map(|r| json!({"date": util::date_str(r.date), "value": r.value}))
            .collect();
        history_out.reverse();
        let decimals =
            vitals_labs::labs_service::display_decimals(current.value, ref_low, ref_high);
        markers.push(json!({
            "marker": marker,
            "value": current.value,
            "unit": current.unit,
            "flag": flag,
            "date": util::date_str(current.date),
            "ref_low": ref_low,
            "ref_high": ref_high,
            "decimals": decimals,
            "history": history_out,
        }));
    }
    markers.sort_by(|a, b| {
        let a_abnormal =
            vitals_labs::labs_service::is_out_of_range(a.get("flag").and_then(Value::as_str));
        let b_abnormal =
            vitals_labs::labs_service::is_out_of_range(b.get("flag").and_then(Value::as_str));
        (!a_abnormal).cmp(&(!b_abnormal)).then_with(|| {
            a.get("marker")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .cmp(b.get("marker").and_then(Value::as_str).unwrap_or_default())
        })
    });
    if markers.is_empty() {
        Ok(json!({}))
    } else {
        Ok(json!({"markers": markers}))
    }
}

/// Documents dated inside the window, newest first. Only these text fields may
/// leave the house: the full text, the doctor's name and the scans never do.
async fn medical_block(conn: &mut Conn, start: Date, end: Date) -> CoreResult<Value> {
    let records = vitals_labs::list_records(
        conn,
        vitals_labs::RecordListFilter {
            start_date: Some(start),
            end_date: Some(end),
            limit: Some(vitals_labs::records_types::MAX_RECORD_LIMIT),
            ..Default::default()
        },
    )
    .await?;
    if records.items.is_empty() {
        return Ok(json!({}));
    }
    Ok(json!({
        "records": records
            .items
            .iter()
            .map(|r| json!({
                "date": util::date_str(r.date),
                "kind": r.kind,
                "title": r.title,
                "specialty": r.specialty,
                "clinic": r.clinic,
                "summary": r.summary,
                "findings": r.findings,
                "recommendations": r.recommendations,
            }))
            .collect::<Vec<_>>(),
    }))
}

async fn glp1_block(conn: &mut Conn, ctx: &Value, start: Date, end: Date) -> CoreResult<Value> {
    let phase = ctx.get("glp1").cloned().unwrap_or_else(|| json!({}));
    let injections: Vec<_> = glp1_service::list_injections(conn)
        .await?
        .into_iter()
        .filter(|i| start <= i.date && i.date <= end)
        .collect();
    let effects: Vec<_> = glp1_service::list_side_effects(conn)
        .await?
        .into_iter()
        .filter(|e| start <= e.date && e.date <= end)
        .collect();
    let current = phase
        .get("drug")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .map(|drug| {
            json!({
                "drug": drug,
                "dose_mg": phase.get("dose_mg").cloned().unwrap_or(Value::Null),
            })
        });
    if current.is_none() && injections.is_empty() && effects.is_empty() {
        return Ok(json!({}));
    }
    let mut injections = injections;
    injections.sort_by_key(|i| i.date);
    let mut effects = effects;
    effects.sort_by_key(|e| e.date);
    Ok(json!({
        "current": current.unwrap_or(Value::Null),
        "doses": injections
            .iter()
            .map(|i| json!({"date": util::date_str(i.date), "drug": i.drug, "dose_mg": i.dose_mg}))
            .collect::<Vec<_>>(),
        "side_effects": effects
            .iter()
            .map(|e| json!({"date": util::date_str(e.date), "effect_type": e.effect_type, "severity": e.severity}))
            .collect::<Vec<_>>(),
    }))
}

async fn hrt_block(conn: &mut Conn, ctx: &Value, start: Date, end: Date) -> CoreResult<Value> {
    let hrt = ctx.get("hrt").cloned().unwrap_or_else(|| json!({}));
    let doses = hrt_service::list_doses(conn, Some(start), Some(end), None).await?;
    let effects: Vec<_> = hrt_service::list_side_effects(conn)
        .await?
        .into_iter()
        .filter(|e| start <= e.date && e.date <= end)
        .collect();
    let cycle = hrt.get("cycle").cloned().unwrap_or(Value::Null);
    let has_cycle = !cycle.is_null() && !is_empty_object(&cycle);
    if !has_cycle && doses.is_empty() && effects.is_empty() {
        return Ok(json!({}));
    }

    let lang = i18n::current_lang();
    let compounds = hrt_service::list_compounds(conn, false, None).await?;
    let names: HashMap<String, String> = compounds
        .iter()
        .map(|c| {
            let name = if lang == "ru" {
                c.name_ru
                    .clone()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| c.name.clone())
            } else {
                c.name.clone()
            };
            (c.key.clone(), name)
        })
        .collect();

    let cycle_out = if has_cycle {
        let compounds_out: Vec<String> = cycle
            .get("compounds")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|k| names.get(k).cloned().unwrap_or_else(|| k.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        json!({
            "name": cycle.get("name").cloned().unwrap_or(Value::Null),
            "start_date": cycle.get("start_date").cloned().unwrap_or(Value::Null),
            "end_date": cycle.get("end_date").cloned().unwrap_or(Value::Null),
            "compounds": compounds_out,
        })
    } else {
        Value::Null
    };

    let mut doses = doses;
    doses.sort_by_key(|d| d.date);
    let mut effects = effects;
    effects.sort_by_key(|e| e.date);
    Ok(json!({
        "cycle": cycle_out,
        "doses": doses
            .iter()
            .map(|d| json!({
                "date": util::date_str(d.date),
                "compound": names.get(&d.compound_key).cloned().unwrap_or_else(|| d.compound_key.clone()),
                "dose": d.dose,
                "unit": d.unit,
            }))
            .collect::<Vec<_>>(),
        "side_effects": effects
            .iter()
            .map(|e| json!({"date": util::date_str(e.date), "effect_type": e.effect_type, "severity": e.severity}))
            .collect::<Vec<_>>(),
    }))
}

async fn supplements_block(conn: &mut Conn) -> CoreResult<Value> {
    let items = vitals_care::supplements_service::list_supplements(conn, true).await?;
    if items.is_empty() {
        return Ok(json!({}));
    }
    Ok(json!({
        "items": items
            .iter()
            .map(|s| json!({"name": s.name, "dose": s.dose, "timing": s.timing}))
            .collect::<Vec<_>>(),
    }))
}

fn garmin_block(stats: &Value) -> Value {
    let current = stats.get("current").cloned().unwrap_or_else(|| json!({}));
    let days = current
        .get("garmin_days")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if days == 0 {
        return json!({});
    }
    let previous = stats.get("previous").cloned().unwrap_or_else(|| json!({}));
    let keys = [
        "sleep_hours",
        "sleep_score",
        "resting_hr",
        "hrv_avg",
        "steps",
    ];
    let mut current_out = Map::new();
    let mut previous_out = Map::new();
    for key in keys {
        current_out.insert(
            key.to_string(),
            current.get(key).cloned().unwrap_or(Value::Null),
        );
        previous_out.insert(
            key.to_string(),
            previous.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    json!({
        "days": days,
        "current": Value::Object(current_out),
        "previous": Value::Object(previous_out),
    })
}

fn workouts_block(ctx: &Value, stats: &Value) -> Value {
    let hevy = ctx.get("hevy").cloned().unwrap_or_else(|| json!({}));
    let current = stats.get("current").cloned().unwrap_or_else(|| json!({}));
    let workouts = current.get("workouts").and_then(Value::as_i64).unwrap_or(0);
    if workouts == 0 {
        return json!({});
    }
    json!({
        "sessions": workouts,
        "mean_gap_days": hevy.get("mean_gap_days").cloned().unwrap_or(Value::Null),
        "volume_per_session_kg": current.get("volume_per_session_kg").cloned().unwrap_or(Value::Null),
    })
}

fn nutrition_block(stats: &Value) -> Value {
    let current = stats.get("current").cloned().unwrap_or_else(|| json!({}));
    let days = current
        .get("nutrition_days_logged")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if days == 0 {
        return json!({});
    }
    json!({
        "days_logged": days,
        "calories_per_day": current.get("calories_per_day").cloned().unwrap_or(Value::Null),
        "protein_per_day_g": current.get("protein_per_day_g").cloned().unwrap_or(Value::Null),
    })
}

fn skincare_block(ctx: &Value, start: Date, end: Date) -> Value {
    let skin = ctx.get("skincare").cloned().unwrap_or(Value::Null);
    if skin.is_null() || is_empty_object(&skin) {
        return json!({});
    }
    let observations: Vec<Value> = skin
        .get("recent_observations")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|o| date_in(o.get("date").unwrap_or(&Value::Null), start, end))
                .map(|o| {
                    json!({
                        "date": o.get("date").cloned().unwrap_or(Value::Null),
                        "inflammation": o.get("inflammation").cloned().unwrap_or(Value::Null),
                        "pih": o.get("pih").cloned().unwrap_or(Value::Null),
                        "zone": o.get("zone").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let active_products = skin.get("active_products").cloned().unwrap_or(Value::Null);
    let has_products = match &active_products {
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        Value::Array(a) => !a.is_empty(),
        Value::Null => false,
        _ => true,
    };
    if observations.is_empty() && !has_products {
        return json!({});
    }
    json!({"active_products": active_products, "observations": observations})
}

async fn genetics_block(conn: &mut Conn) -> CoreResult<Value> {
    let variants = vitals_labs::genetics_service::list_variants(conn).await?;
    let rows: Vec<Value> = variants
        .iter()
        .filter(|v| v.interpretation.as_deref().is_some_and(|i| !i.is_empty()))
        .map(|v| {
            json!({
                "gene": v.gene,
                "rsid": v.rsid,
                "genotype": v.genotype,
                "interpretation": v.interpretation,
            })
        })
        .collect();
    if rows.is_empty() {
        Ok(json!({}))
    } else {
        Ok(json!({"variants": rows}))
    }
}

async fn signals_block(conn: &mut Conn, start: Date, end: Date) -> CoreResult<Value> {
    let rows = vitals_signals::signals_service::list_signals(
        conn,
        None,
        Some("symptom"),
        Some(start),
        Some(end),
        false,
        1000,
    )
    .await?;
    let mut items: Vec<Value> = rows
        .iter()
        .filter_map(|s| {
            let what = s.note.as_deref().unwrap_or("").trim();
            if what.is_empty() {
                return None;
            }
            let severity = s
                .value_num
                .filter(|v| (1.0..=5.0).contains(v))
                .map(|v| v as i64);
            Some(json!({
                "date": util::date_str(s.date),
                "what": what,
                "severity": severity,
            }))
        })
        .collect();
    items.sort_by_key(|i| {
        i.get("date")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    });
    if items.is_empty() {
        Ok(json!({}))
    } else {
        Ok(json!({"symptoms": items}))
    }
}

// ── Lifecycle ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct CreateReportRequest {
    pub title: String,
    pub domains: Vec<String>,
    pub period_start: Date,
    pub period_end: Date,
    pub expires_days: i64,
    pub note: Option<String>,
    pub labs_flagged_only: bool,
    pub preset: Option<String>,
    pub enabled: Option<EnabledModules>,
}

#[derive(Debug, Clone)]
pub struct CreatedReport {
    pub row: DbRow,
    pub password: String,
}

fn token_urlsafe(bytes: usize) -> String {
    let mut rng = rand::rng();
    let mut buf = vec![0u8; bytes];
    rng.fill(&mut buf[..]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// Freeze a document and publish it. The caller commits. Returns the row and
/// the plaintext password, which exists only in this return value.
pub async fn create_report(
    conn: &mut Conn,
    req: &CreateReportRequest,
) -> CoreResult<CreatedReport> {
    let snapshot = build_snapshot(
        conn,
        &SnapshotRequest {
            domains: req.domains.clone(),
            period_start: req.period_start,
            period_end: req.period_end,
            labs_flagged_only: req.labs_flagged_only,
            enabled: req.enabled.clone(),
        },
    )
    .await?;
    let password = generate_password();
    let password_hash = vitals_security::passwords::hash_password_async(password.clone())
        .await
        .map_err(|e| CoreError::Internal(format!("bcrypt: {e}")))?;
    let token = token_urlsafe(32);
    let title: String = req.title.trim().chars().take(120).collect();
    let period_start = snapshot
        .get("period")
        .and_then(|p| p.get("start"))
        .and_then(Value::as_str)
        .and_then(vitals_core::timeutils::parse_date)
        .unwrap_or(req.period_start);
    let period_end = snapshot
        .get("period")
        .and_then(|p| p.get("end"))
        .and_then(Value::as_str)
        .and_then(vitals_core::timeutils::parse_date)
        .unwrap_or(req.period_end);
    let domains = snapshot
        .get("domains")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let note = req
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    let now = db_now();
    let expires_at = now_local() + req.expires_days.max(1).days();
    let id = conn
        .insert(
            "INSERT INTO shared_reports \
             (created_at, updated_at, token, password_hash, title, preset, domains, period_start, period_end, \
              labs_flagged_only, note, snapshot, expires_at, opened_count) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
                token.into(),
                password_hash.into(),
                title.into(),
                req.preset.clone().into(),
                SqlVal::Json(Value::Array(domains)),
                period_start.into(),
                period_end.into(),
                req.labs_flagged_only.into(),
                note.into(),
                SqlVal::Json(snapshot),
                SqlVal::DateTime(expires_at),
                0i64.into(),
            ],
        )
        .await?;
    let row = conn
        .query_one("SELECT * FROM shared_reports WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Internal("created share report not found".to_string()))?;
    Ok(CreatedReport { row, password })
}

pub async fn list_reports(conn: &mut Conn) -> CoreResult<Vec<DbRow>> {
    conn.query_all(
        "SELECT id, created_at, updated_at, token, title, preset, domains, \
         period_start, period_end, labs_flagged_only, note, expires_at, \
         revoked_at, opened_count, last_opened_at, \
         (snapshot IS NOT NULL) AS has_snapshot \
         FROM shared_reports ORDER BY created_at DESC, id DESC",
        vec![],
    )
    .await
}

pub async fn get_report(conn: &mut Conn, report_id: i64) -> CoreResult<Option<DbRow>> {
    conn.query_one(
        "SELECT * FROM shared_reports WHERE id = ?",
        params![report_id],
    )
    .await
}

/// The row behind a public token, or `None`. One `None` for unknown, revoked,
/// expired and purged alike.
pub async fn resolve_public(conn: &mut Conn, token: &str) -> CoreResult<Option<DbRow>> {
    if token.is_empty() {
        return Ok(None);
    }
    let row = conn
        .query_one(
            "SELECT * FROM shared_reports WHERE token = ?",
            params![token],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.opt_datetime("revoked_at").is_some() || row.opt_json("snapshot").is_none() {
        return Ok(None);
    }
    if let Some(expires_at) = row.opt_datetime("expires_at") {
        if expires_at <= now_local() {
            return Ok(None);
        }
    }
    Ok(Some(row))
}

/// Count one successful open. The caller commits.
pub async fn register_open(conn: &mut Conn, report_id: i64) -> CoreResult<()> {
    conn.execute(
        "UPDATE shared_reports SET opened_count = COALESCE(opened_count, 0) + 1, last_opened_at = ? WHERE id = ?",
        params![now_local(), report_id],
    )
    .await?;
    Ok(())
}

/// Kill the link now. The snapshot goes with it.
pub async fn revoke(conn: &mut Conn, report_id: i64) -> CoreResult<bool> {
    let updated = conn
        .execute(
            "UPDATE shared_reports SET revoked_at = ?, snapshot = NULL WHERE id = ? AND revoked_at IS NULL",
            params![now_local(), report_id],
        )
        .await?;
    Ok(updated > 0)
}

pub async fn delete_report(conn: &mut Conn, report_id: i64) -> CoreResult<bool> {
    let deleted = conn
        .execute(
            "DELETE FROM shared_reports WHERE id = ?",
            params![report_id],
        )
        .await?;
    Ok(deleted > 0)
}

/// Empty the snapshot of every dead link; keep the metadata. Returns the count.
pub async fn purge_expired(conn: &mut Conn, now: Option<DateTime>) -> CoreResult<i64> {
    let moment = now.unwrap_or_else(now_local);
    let purged = conn
        .execute(
            "UPDATE shared_reports SET snapshot = NULL WHERE expires_at <= ? AND snapshot IS NOT NULL",
            params![moment],
        )
        .await?;
    Ok(purged as i64)
}

/// Daily sweep — see [`purge_expired`].
pub async fn purge_job(db: &Db) -> CoreResult<i64> {
    let mut conn = db.acquire().await?;
    let purged = purge_expired(&mut conn, None).await?;
    conn.commit().await?;
    if purged > 0 {
        tracing::info!("shared reports: cleared {} expired snapshot(s)", purged);
    }
    Ok(purged)
}

// ── Window utils ─────────────────────────────────────────────────────────────

/// `days` **complete** days, ending yesterday.
pub fn window_for(days: i64) -> (Date, Date) {
    let end = today_local() - 1.day();
    (end - (days.max(1) - 1).days(), end)
}

/// A window the reader picked, trimmed to days that are actually over.
pub fn clamp_window(start: Date, end: Date) -> (Date, Date) {
    let yesterday = today_local() - 1.day();
    let end = end.min(yesterday);
    (start.min(end), end)
}

/// What the custom-range inputs open on.
pub fn default_period() -> (Date, Date) {
    window_for(90)
}

pub fn default_period_days(days: i64) -> (Date, Date) {
    window_for(days)
}

/// The form's period choice → `(start, end)`.
pub async fn resolve_period(
    conn: &mut Conn,
    period: &str,
    period_start: Option<&str>,
    period_end: Option<&str>,
) -> CoreResult<(Date, Date)> {
    if period == "custom" {
        let (Some(start), Some(end)) = (period_start, period_end) else {
            return Err(CoreError::Validation(
                "custom period requires period_start and period_end".to_string(),
            ));
        };
        let start = vitals_core::timeutils::parse_date(start)
            .ok_or_else(|| CoreError::Validation(format!("invalid period_start: {start}")))?;
        let end = vitals_core::timeutils::parse_date(end)
            .ok_or_else(|| CoreError::Validation(format!("invalid period_end: {end}")))?;
        if end < start {
            return Err(CoreError::Validation(
                "period_end cannot be before period_start".to_string(),
            ));
        }
        return Ok((start, end));
    }
    if period == "all" {
        let (_, end) = window_for(1);
        let start = earliest_data_date(conn).await?.unwrap_or(end);
        return Ok((start, end));
    }
    let days = period.parse::<i64>().unwrap_or(90);
    Ok(window_for(days))
}

/// The oldest dated row in any domain a report can carry — what "all time"
/// means.
pub async fn earliest_data_date(conn: &mut Conn) -> CoreResult<Option<Date>> {
    let sql = "SELECT MIN(d) AS m FROM (\
        SELECT MIN(date) AS d FROM \"weight_logs\" UNION ALL \
        SELECT MIN(date) AS d FROM \"lab_results\" UNION ALL \
        SELECT MIN(date) AS d FROM \"medical_records\" UNION ALL \
        SELECT MIN(date) AS d FROM \"garmin_daily\" UNION ALL \
        SELECT MIN(date) AS d FROM \"hevy_workouts\" UNION ALL \
        SELECT MIN(date) AS d FROM \"meal_logs\" UNION ALL \
        SELECT MIN(date) AS d FROM \"hrt_doses\" UNION ALL \
        SELECT MIN(date) AS d FROM \"glp1_injections\" UNION ALL \
        SELECT MIN(date) AS d FROM \"body_scans\" UNION ALL \
        SELECT MIN(date) AS d FROM \"signals\"\
    ) AS earliest";
    let row = conn.query_one(sql, vec![]).await?;
    Ok(row.and_then(|r| r.opt_date("m")))
}

// ── Full view collection for API / UI ───────────────────────────────────────

/// Collect everything needed by the Share dashboard in one round-trip.
pub async fn collect(
    conn: &mut Conn,
    enabled_modules: Option<&EnabledModules>,
) -> CoreResult<Value> {
    let reports = list_reports(conn).await?;
    let (default_start, default_end) = default_period();
    let moment = now_local();

    let mut report_items: Vec<Value> = Vec::with_capacity(reports.len());
    for r in &reports {
        let state = if r.opt_datetime("revoked_at").is_some() {
            "revoked"
        } else if r
            .opt_datetime("expires_at")
            .map(|e| e <= moment)
            .unwrap_or(false)
        {
            "expired"
        } else {
            "live"
        };
        let domains: Vec<Value> = r
            .opt_json("domains")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .collect();
        report_items.push(json!({
            "id": r.int("id"),
            "token": r.str("token").unwrap_or_default(),
            "title": r.str("title").unwrap_or_default(),
            "preset": r.opt_str("preset"),
            "domains": domains,
            "period_start": r.opt_date("period_start").map(util::date_str),
            "period_end": r.opt_date("period_end").map(util::date_str),
            "expires_at": r.opt_datetime("expires_at").map(util::datetime_iso),
            "created_at": r.opt_datetime("created_at").map(util::datetime_iso),
            "revoked_at": r.opt_datetime("revoked_at").map(util::datetime_iso),
            "opened_count": r.int("opened_count").unwrap_or(0),
            "last_opened_at": r.opt_datetime("last_opened_at").map(util::datetime_iso),
            "state": state,
            "url": format!("/r/{}", r.str("token").unwrap_or_default()),
            "has_snapshot": r.opt_bool("has_snapshot").unwrap_or_else(|| r.opt_json("snapshot").is_some()),
        }));
    }

    let mut presets = Map::new();
    for (key, domains, flagged) in PRESETS {
        let resolved = resolve_domains(
            &domains.iter().map(|d| (*d).to_string()).collect::<Vec<_>>(),
            enabled_modules,
        );
        presets.insert(
            (*key).to_string(),
            json!({"domains": resolved, "labs_flagged_only": flagged}),
        );
    }

    Ok(json!({
        "reports": report_items,
        "available_domains": available_domains(enabled_modules),
        "presets": Value::Object(presets),
        "period_choices": PERIOD_CHOICES,
        "expiry_choices": EXPIRY_CHOICES,
        "default_expiry": DEFAULT_EXPIRY_DAYS,
        "default_start": util::date_str(default_start),
        "default_end": util::date_str(default_end),
        "today": util::date_str(today_local()),
    }))
}
