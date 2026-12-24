//! Body-composition scan service — InBody / МедАсс (BIA).
//!
//! Ported from `vitals/services/body_scan_service.py`. A scan is an upload (or
//! agent/manual entry) of a bioimpedance analyzer sheet; every printed metric is
//! captured generically, normalized through `vitals_core::body_metrics`, and the
//! scan's weight is bridged into the weight domain.

use crate::util::{format_message_g, opt_date_str, parse_date_safe, value_as_f64};
use crate::weight_service;
use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use vitals_core::alerts_service;
use vitals_core::body_metrics::{self, canonical_segment, normalize_metric, CAT_OTHER};
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Severity, Source};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::params;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{db_now, today_local};

pub const DOMAIN: &str = "body_comp";
pub const VISCERAL_ALERT_KEY: &str = "body_comp.visceral_high";
pub const PHASE_ALERT_KEY: &str = "body_comp.phase_low";

/// Vision prompt used by the two-step upload flow.
pub const EXTRACT_SYSTEM: &str = concat!(
    "You are a body-composition analyzer parser (InBody / МедАсс / bioimpedance). ",
    "Extract EVERY printed metric from the device sheet image(s). Respond ONLY with ",
    "JSON of the form: {\"date\": \"YYYY-MM-DD\"|null, \"device\": string|null, \"metrics\": ",
    "[{\"label\": string, \"value\": number, \"unit\": string|null, \"ref_low\": number|null, ",
    "\"ref_high\": number|null, \"segment\": string|null}]}. ",
    "label = the metric name exactly as printed (keep its original language). ",
    "value = a plain number only (no ranges or units inside it). ",
    "unit = the printed unit or null. ref_low/ref_high = the normal/target range ",
    "bounds when shown, else null. segment = one of right_arm,left_arm,trunk,",
    "right_leg,left_leg for per-limb segmental rows, otherwise null. For a ",
    "per-limb row the label names what is measured, not the limb: the section ",
    "it is printed in (e.g. \"Segmental Lean Analysis\", \"Segmental Fat ",
    "Analysis\", \"ECW/TBW\", \"Z(Ω) 50 kHz\"); a kg value and a % value of ",
    "the same limb are two rows with their own units. Skip the history/trend ",
    "columns of earlier measurements — only this measurement's values. Use the ",
    "measurement date. If a field is unknown use null. Never invent metrics."
);

/// Display labels for canonical segments (chart-builder picklist; Russian).
pub static SEGMENT_LABELS_RU: std::sync::LazyLock<
    std::collections::HashMap<&'static str, &'static str>,
> = std::sync::LazyLock::new(|| {
    std::collections::HashMap::from([
        ("right_arm", "правая рука"),
        ("left_arm", "левая рука"),
        ("trunk", "туловище"),
        ("right_leg", "правая нога"),
        ("left_leg", "левая нога"),
    ])
});

pub fn segment_label_ru(segment: &str) -> Option<&'static str> {
    SEGMENT_LABELS_RU.get(segment).copied()
}

// ── Persisted row structs ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BodyScanMetric {
    pub id: i64,
    pub scan_id: i64,
    pub metric_key: String,
    pub label: String,
    pub value: f64,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub segment: Option<String>,
    pub category: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BodyScan {
    pub id: i64,
    pub device: Option<String>,
    pub file_key: Option<String>,
    pub raw_payload_id: Option<i64>,
    pub note: Option<String>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
    pub metrics: Vec<BodyScanMetric>,
}

fn body_scan_from_row(row: &DbRow) -> CoreResult<BodyScan> {
    Ok(BodyScan {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("body_scans.id missing".to_string()))?,
        device: row.opt_str("device").filter(|d| !d.is_empty()),
        file_key: row.opt_str("file_key"),
        raw_payload_id: row.opt_int("raw_payload_id"),
        note: row.opt_str("note"),
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("body_scans.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row
            .str("source")
            .unwrap_or_else(|| Source::BodyScan.as_str().to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
        metrics: Vec::new(),
    })
}

fn body_scan_metric_from_row(row: &DbRow) -> CoreResult<BodyScanMetric> {
    Ok(BodyScanMetric {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("body_scan_metrics.id missing".to_string()))?,
        scan_id: row
            .opt_int("scan_id")
            .ok_or_else(|| CoreError::Db("body_scan_metrics.scan_id missing".to_string()))?,
        metric_key: row
            .str("metric_key")
            .ok_or_else(|| CoreError::Db("body_scan_metrics.metric_key missing".to_string()))?,
        label: row
            .str("label")
            .ok_or_else(|| CoreError::Db("body_scan_metrics.label missing".to_string()))?,
        value: row
            .float("value")
            .ok_or_else(|| CoreError::Db("body_scan_metrics.value missing".to_string()))?,
        unit: row.opt_str("unit"),
        ref_low: row.opt_float("ref_low"),
        ref_high: row.opt_float("ref_high"),
        segment: row.opt_str("segment").filter(|s| !s.is_empty()),
        category: row.str("category").unwrap_or_else(|| CAT_OTHER.to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

async fn metrics_for_scan(conn: &mut Conn, scan_id: i64) -> CoreResult<Vec<BodyScanMetric>> {
    let rows = conn
        .query_all(
            "SELECT * FROM body_scan_metrics WHERE scan_id = ? ORDER BY id",
            params![scan_id],
        )
        .await?;
    rows.iter().map(body_scan_metric_from_row).collect()
}

async fn metrics_for_scans(
    conn: &mut Conn,
    scan_ids: &[i64],
) -> CoreResult<HashMap<i64, Vec<BodyScanMetric>>> {
    let mut map: HashMap<i64, Vec<BodyScanMetric>> = HashMap::new();
    if scan_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = vec!["?"; scan_ids.len()].join(", ");
    let sql =
        format!("SELECT * FROM body_scan_metrics WHERE scan_id IN ({placeholders}) ORDER BY id");
    let bind: Vec<SqlVal> = scan_ids.iter().copied().map(SqlVal::Int).collect();
    let rows = conn.query_all(&sql, bind).await?;
    for row in &rows {
        let metric = body_scan_metric_from_row(row)?;
        map.entry(metric.scan_id).or_default().push(metric);
    }
    Ok(map)
}

// ── Vision extraction (optional auto-fill) ────────────────────────────────────

/// Minimal LLM contract used by `extract_from_file`; the integrations crate
/// implements this around its OpenRouter client.
#[async_trait]
pub trait VisionExtractor: Send + Sync {
    async fn extract_json(
        &self,
        prompt: &str,
        system: &str,
        image_urls: &[String],
    ) -> CoreResult<Value>;
}

/// Base64 `data:` URL for a single image (defaults to jpeg if unknown).
pub fn image_data_url(content_type: &str, file_bytes: &[u8]) -> String {
    vitals_integrations::vision::image_data_url(content_type, file_bytes)
}

/// Turn an uploaded image into one image data URL, or render PDF pages to PNG
/// data URLs (up to 10 pages at 150 dpi) via the shared integrations vision
/// layer off the async runtime thread.
pub async fn file_to_image_urls(
    file_bytes: &[u8],
    content_type: &str,
    filename: Option<&str>,
) -> CoreResult<Vec<String>> {
    vitals_integrations::vision::file_to_image_urls_async(file_bytes, content_type, filename, 10)
        .await
        .map_err(|e| CoreError::Validation(e.to_string()))
}

/// Send the sheet to the vision model and return the parsed structured dict.
pub async fn extract_from_file(
    file_bytes: &[u8],
    llm: &dyn VisionExtractor,
    content_type: &str,
    filename: Option<&str>,
) -> CoreResult<Value> {
    let urls = file_to_image_urls(file_bytes, content_type, filename).await?;
    extract_with_urls(llm, &urls).await
}

/// Extraction from already-rendered page URLs (multi-page PDFs).
pub async fn extract_with_urls(
    llm: &dyn VisionExtractor,
    image_urls: &[String],
) -> CoreResult<Value> {
    llm.extract_json(
        "Extract every metric from this body-composition analyzer report.",
        EXTRACT_SYSTEM,
        image_urls,
    )
    .await
}

// ── Normalization (pure) ──────────────────────────────────────────────────────

/// Python `_num`: numeric JSON / numeric string -> f64, empty / junk -> None.
pub fn num(v: Option<&Value>) -> Option<f64> {
    value_as_f64(v)
}

/// Python `_parse_date`: first ten characters of a string, ISO date.
pub fn parse_date_value(v: Option<&Value>) -> Option<Date> {
    let raw = v?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    parse_date_safe(raw)
}

/// Normalize one metric dict (vision preview, web confirm, or agent call).
pub fn normalize_item(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    let label_raw = obj
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let value = num(obj.get("value"))?;
    if !value.is_finite() {
        return None;
    }
    let seg_in = obj.get("segment").and_then(|v| v.as_str());
    let unit_in = obj.get("unit").and_then(|v| v.as_str());
    let (key, category, segment): (String, String, Option<String>) = if !label_raw.is_empty() {
        let (key, category, segment) = normalize_metric(label_raw, seg_in, unit_in);
        (key, category.to_string(), segment.map(|s| s.to_string()))
    } else {
        let key = obj
            .get("metric_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let spec = body_metrics::metric_def(key);
        let category = obj
            .get("category")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| spec.map(|s| s.category.to_string()))
            .unwrap_or_else(|| CAT_OTHER.to_string());
        let segment = canonical_segment(seg_in).map(str::to_string);
        (key.to_string(), category, segment)
    };
    let label = if !label_raw.is_empty() {
        label_raw.to_string()
    } else {
        let lang = i18n::current_lang();
        body_metrics::display_name(&key, &lang)
            .or_else(|| body_metrics::display_name(&key, "en"))
            .map(str::to_string)
            .unwrap_or_else(|| key.clone())
    };
    let unit = obj
        .get("unit")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    Some(json!({
        "metric_key": key,
        "label": label,
        "value": value,
        "unit": unit,
        "ref_low": num(obj.get("ref_low")),
        "ref_high": num(obj.get("ref_high")),
        "segment": segment,
        "category": category,
    }))
}

/// Merge rows that state the same thing twice; a differing value is kept.
pub fn dedupe_rows(rows: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashMap<(String, Option<String>, u64), usize> =
        std::collections::HashMap::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let Some(metric_key) = obj.get("metric_key").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(value) = obj.get("value").and_then(|v| v.as_f64()) else {
            continue;
        };
        let segment = obj
            .get("segment")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let ident = (metric_key.to_string(), segment, value.to_bits());
        if let Some(&idx) = seen.get(&ident) {
            let first = &mut out[idx];
            for field in ["unit", "ref_low", "ref_high"] {
                let missing = first.get(field).map(|v| v.is_null()).unwrap_or(true);
                if !missing {
                    continue;
                }
                let replacement = obj.get(field).cloned().unwrap_or(Value::Null);
                if replacement.is_null() {
                    continue;
                }
                if let Some(first_obj) = first.as_object_mut() {
                    first_obj.insert(field.to_string(), replacement);
                }
            }
            continue;
        }
        seen.insert(ident, out.len());
        out.push(row.clone());
    }
    out
}

/// Pure: turn a raw vision dict into normalized, editable metric rows.
pub fn normalize_extracted(extracted: &Value) -> Vec<Value> {
    let Some(items) = extracted.get("metrics").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let rows: Vec<Value> = items.iter().filter_map(normalize_item).collect();
    dedupe_rows(&rows)
}

// ── Persistence ───────────────────────────────────────────────────────────────

/// Persist a scan and its metrics (owner-edited rows), stamp the raw payload
/// processed, and bridge weight into the weight domain. Does not commit.
#[allow(clippy::too_many_arguments)]
pub async fn save_scan(
    conn: &mut Conn,
    on_date: Date,
    device: Option<&str>,
    file_key: Option<&str>,
    raw_payload_id: Option<i64>,
    metrics: &[Value],
    note: Option<&str>,
    source: &str,
    override_flag: bool,
) -> CoreResult<BodyScan> {
    conflict_engine::enforce(
        conn,
        Domain::BodyComp.as_str(),
        Some(json!({"scan": true})),
        override_flag,
        &format!("body_scan:{on_date}"),
        false,
    )
    .await?;

    let now = db_now();
    let device = device.filter(|d| !d.is_empty());
    let scan_id = conn
        .insert(
            "INSERT INTO body_scans \
             (device, file_key, raw_payload_id, note, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                device,
                file_key,
                raw_payload_id,
                note,
                on_date,
                DOMAIN,
                source,
                now,
                now
            ],
        )
        .await?;

    let normalized = dedupe_rows(
        &metrics
            .iter()
            .filter_map(normalize_item)
            .collect::<Vec<Value>>(),
    );
    for n in &normalized {
        let metric_key = n
            .get("metric_key")
            .and_then(|v| v.as_str())
            .unwrap_or("metric");
        let label = n
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or(metric_key);
        let value = n.get("value").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let unit = n.get("unit").and_then(|v| v.as_str());
        let ref_low = n.get("ref_low").and_then(|v| v.as_f64());
        let ref_high = n.get("ref_high").and_then(|v| v.as_f64());
        let segment = n.get("segment").and_then(|v| v.as_str());
        let category = n
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or(CAT_OTHER);
        conn.execute(
            "INSERT INTO body_scan_metrics \
             (scan_id, metric_key, label, value, unit, ref_low, ref_high, segment, category, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                scan_id,
                metric_key,
                label,
                value,
                unit,
                ref_low,
                ref_high,
                segment,
                category,
                now,
                now
            ],
        )
        .await?;
    }

    // Mark the verbatim vision payload processed (the original extraction stays
    // intact as an audit trail; the owner's edits live in the normalized rows).
    if let Some(raw_id) = raw_payload_id {
        raw_payload_service::mark_processed(conn, raw_id).await?;
    }

    // Bridge the scan's weight into the weight domain as the body_scan source.
    if let Some(w) = body_metrics::weight_from_scan(&normalized) {
        if w > 0.0 {
            weight_service::log_weight(
                conn,
                on_date,
                w,
                Source::BodyScan.as_str(),
                None,
                None,
                override_flag,
            )
            .await?;
        }
    }

    get_scan(conn, scan_id)
        .await?
        .ok_or_else(|| CoreError::Internal("saved body scan not found".to_string()))
}

/// Store the raw payload + save a scan straight from a vision dict.
pub async fn ingest_extracted(
    conn: &mut Conn,
    extracted: &Value,
    file_key: Option<&str>,
    device: Option<&str>,
) -> CoreResult<BodyScan> {
    let on_date = parse_date_value(extracted.get("date")).unwrap_or_else(today_local);
    let device = device
        .filter(|d| !d.is_empty())
        .or_else(|| extracted.get("device").and_then(|v| v.as_str()));
    let external_id = file_key
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            extracted.to_string().hash(&mut hasher);
            format!("body_scan:{}:{:016x}", on_date, hasher.finish())
        });
    let raw_row = raw_payload_service::upsert_raw_payload(
        conn,
        DOMAIN,
        Source::BodyScan.as_str(),
        &external_id,
        extracted.clone(),
    )
    .await?;
    let raw_id = raw_row
        .opt_int("id")
        .ok_or_else(|| CoreError::Internal("raw payload missing id".to_string()))?;
    let rows = normalize_extracted(extracted);
    save_scan(
        conn,
        on_date,
        device,
        file_key,
        Some(raw_id),
        &rows,
        None,
        Source::BodyScan.as_str(),
        false,
    )
    .await
}

// ── Reads ─────────────────────────────────────────────────────────────────────

pub async fn list_scans(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<BodyScan>> {
    let mut sql = String::from("SELECT * FROM body_scans");
    let mut conditions: Vec<&str> = Vec::new();
    let mut bind: Vec<SqlVal> = Vec::new();
    if let Some(start) = start {
        conditions.push("date >= ?");
        bind.push(start.into());
    }
    if let Some(end) = end {
        conditions.push("date <= ?");
        bind.push(end.into());
    }
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY date DESC, id DESC");
    let rows = conn.query_all(&sql, bind).await?;
    let mut scans = Vec::with_capacity(rows.len());
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let scan = body_scan_from_row(row)?;
        ids.push(scan.id);
        scans.push(scan);
    }
    let mut metrics_map = metrics_for_scans(conn, &ids).await?;
    for scan in &mut scans {
        if let Some(metrics) = metrics_map.remove(&scan.id) {
            scan.metrics = metrics;
        }
    }
    Ok(scans)
}

pub async fn get_scan(conn: &mut Conn, scan_id: i64) -> CoreResult<Option<BodyScan>> {
    let Some(row) = conn
        .query_one("SELECT * FROM body_scans WHERE id = ?", params![scan_id])
        .await?
    else {
        return Ok(None);
    };
    let mut scan = body_scan_from_row(&row)?;
    scan.metrics = metrics_for_scan(conn, scan.id).await?;
    Ok(Some(scan))
}

pub async fn latest_scan(conn: &mut Conn) -> CoreResult<Option<BodyScan>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM body_scans ORDER BY date DESC, id DESC LIMIT 1",
            vec![],
        )
        .await?
    else {
        return Ok(None);
    };
    let mut scan = body_scan_from_row(&row)?;
    scan.metrics = metrics_for_scan(conn, scan.id).await?;
    Ok(Some(scan))
}

/// Chronological series for one metric (optionally a single segment).
pub async fn metric_history(
    conn: &mut Conn,
    metric_key: &str,
    segment: Option<&str>,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<Value>> {
    let mut sql = String::from(
        "SELECT m.*, s.date AS scan_date FROM body_scan_metrics m \
         JOIN body_scans s ON m.scan_id = s.id WHERE m.metric_key = ?",
    );
    let mut bind: Vec<SqlVal> = vec![metric_key.into()];
    if let Some(seg) = canonical_segment(segment) {
        sql.push_str(" AND m.segment = ?");
        bind.push(seg.into());
    }
    if let Some(start) = start {
        sql.push_str(" AND s.date >= ?");
        bind.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND s.date <= ?");
        bind.push(end.into());
    }
    sql.push_str(" ORDER BY s.date, m.id");
    let rows = conn.query_all(&sql, bind).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let date = row.opt_date("scan_date").or_else(|| row.opt_date("date"));
        out.push(json!({
            "date": opt_date_str(date),
            "value": row.float("value"),
            "unit": row.opt_str("unit"),
            "segment": row.opt_str("segment"),
            "ref_low": row.opt_float("ref_low"),
            "ref_high": row.opt_float("ref_high"),
        }));
    }
    Ok(out)
}

/// Distinct `(metric_key, segment)` pairs present across all scans.
pub async fn available_metrics(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let rows = conn
        .query_all(
            "SELECT DISTINCT metric_key, segment FROM body_scan_metrics \
             ORDER BY metric_key, segment",
            vec![],
        )
        .await?;
    let lang = i18n::current_lang();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let metric_key = row.str("metric_key").unwrap_or_default();
        let segment = row.opt_str("segment").filter(|s| !s.is_empty());
        let label = body_metrics::display_name(&metric_key, &lang)
            .or_else(|| body_metrics::display_name(&metric_key, "en"))
            .map(str::to_string)
            .unwrap_or_else(|| metric_key.clone());
        if let Some(segment) = segment {
            let seg_label = if lang == "ru" {
                segment_label_ru(&segment).unwrap_or(&segment)
            } else {
                &segment
            };
            out.push(json!({
                "value": format!("{metric_key}:{segment}"),
                "label": format!("{label} — {seg_label}"),
            }));
        } else {
            out.push(json!({"value": metric_key, "label": label}));
        }
    }
    Ok(out)
}

/// BIA body-fat % and LBM series (latest scan per date) for the weight chart.
pub async fn bia_chart_points(conn: &mut Conn) -> CoreResult<Value> {
    let rows = conn
        .query_all("SELECT * FROM body_scans ORDER BY date, id", vec![])
        .await?;
    let mut scans = Vec::with_capacity(rows.len());
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let scan = body_scan_from_row(row)?;
        ids.push(scan.id);
        scans.push(scan);
    }
    let mut metrics_map = metrics_for_scans(conn, &ids).await?;
    let mut by_date: std::collections::BTreeMap<Date, BodyScan> = std::collections::BTreeMap::new();
    for mut scan in scans {
        if let Some(metrics) = metrics_map.remove(&scan.id) {
            scan.metrics = metrics;
        }
        by_date.insert(scan.date, scan); // ascending id -> latest per date wins
    }
    let mut bf = Vec::new();
    let mut lbm = Vec::new();
    for (date, scan) in by_date {
        let values = scan_metric_values(&scan.metrics);
        if let Some(b) = body_metrics::body_fat_pct_from_scan(&values) {
            bf.push(json!({"date": date.to_string(), "value": b}));
        }
        if let Some(l) = body_metrics::lbm_from_scan(&values, None) {
            lbm.push(json!({"date": date.to_string(), "value": l}));
        }
    }
    Ok(json!({"bf": bf, "lbm": lbm}))
}

fn scan_metric_values(metrics: &[BodyScanMetric]) -> Vec<Value> {
    metrics
        .iter()
        .map(|m| {
            json!({
                "metric_key": m.metric_key,
                "value": m.value,
                "segment": m.segment,
            })
        })
        .collect()
}

/// Delete a scan and its metrics. Returns false if not found.
pub async fn delete_scan(conn: &mut Conn, scan_id: i64) -> CoreResult<bool> {
    // SQLite test DBs don't enforce FK cascades, so delete the children first.
    conn.execute(
        "DELETE FROM body_scan_metrics WHERE scan_id = ?",
        params![scan_id],
    )
    .await?;
    let affected = conn
        .execute("DELETE FROM body_scans WHERE id = ?", params![scan_id])
        .await?;
    Ok(affected > 0)
}

// ── Alerts (light) ────────────────────────────────────────────────────────────

/// Raise/clear passive `info` alerts from the latest scan: visceral fat above
/// its printed range, or phase angle below it. Bound to the scan id, so a
/// dismissal sticks forever for that scan.
pub async fn refresh_alerts(conn: &mut Conn) -> CoreResult<()> {
    let Some(scan) = latest_scan(conn).await? else {
        alerts_service::resolve_superseded(conn, VISCERAL_ALERT_KEY, None, None).await?;
        alerts_service::resolve_superseded(conn, PHASE_ALERT_KEY, None, None).await?;
        return Ok(());
    };

    let entity = scan.id.to_string();
    alerts_service::resolve_superseded(conn, VISCERAL_ALERT_KEY, Some(&entity), None).await?;
    alerts_service::resolve_superseded(conn, PHASE_ALERT_KEY, Some(&entity), None).await?;

    let mut by_key: std::collections::HashMap<&str, &BodyScanMetric> =
        std::collections::HashMap::new();
    for m in &scan.metrics {
        by_key.insert(m.metric_key.as_str(), m);
    }
    let lang = i18n::current_lang();

    let vfa = by_key
        .get("visceral_fat_area")
        .copied()
        .or_else(|| by_key.get("visceral_fat_level").copied());
    if let Some(vfa) = vfa {
        if let Some(ref_high) = vfa.ref_high {
            if vfa.value > ref_high
                && !alerts_service::was_ever_dismissed(conn, VISCERAL_ALERT_KEY, &entity).await?
            {
                let unit = vfa
                    .unit
                    .as_deref()
                    .filter(|u| !u.is_empty())
                    .map(|u| format!(" {u}"))
                    .unwrap_or_default();
                let message = format_message_g(
                    &lang,
                    "alert.body_visceral_high",
                    &[("value", vfa.value)],
                    &[("unit", &unit)],
                );
                alerts_service::raise_alert(
                    conn,
                    Domain::BodyComp.as_str(),
                    Severity::Info.as_str(),
                    &message,
                    VISCERAL_ALERT_KEY,
                    &entity,
                    false,
                )
                .await?;
                return refresh_phase_alert(conn, &by_key, &entity, &lang).await;
            }
        }
    }
    alerts_service::resolve_by_key(conn, VISCERAL_ALERT_KEY, &entity).await?;
    refresh_phase_alert(conn, &by_key, &entity, &lang).await
}

async fn refresh_phase_alert(
    conn: &mut Conn,
    by_key: &std::collections::HashMap<&str, &BodyScanMetric>,
    entity: &str,
    lang: &str,
) -> CoreResult<()> {
    if let Some(phase) = by_key.get("phase_angle").copied() {
        if let Some(ref_low) = phase.ref_low {
            if phase.value < ref_low
                && !alerts_service::was_ever_dismissed(conn, PHASE_ALERT_KEY, entity).await?
            {
                let message =
                    format_message_g(lang, "alert.body_phase_low", &[("value", phase.value)], &[]);
                alerts_service::raise_alert(
                    conn,
                    Domain::BodyComp.as_str(),
                    Severity::Info.as_str(),
                    &message,
                    PHASE_ALERT_KEY,
                    entity,
                    false,
                )
                .await?;
                return Ok(());
            }
        }
    }
    alerts_service::resolve_by_key(conn, PHASE_ALERT_KEY, entity).await?;
    Ok(())
}
