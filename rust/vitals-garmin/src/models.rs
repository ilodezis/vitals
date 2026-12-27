//! Data model constants and row structs for the Garmin domain.

use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vitals_core::db::{DbRow, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::parse_datetime;

pub const DOMAIN: &str = "garmin";
pub const SOURCE_GARMIN_API: &str = "garmin_api";
pub const SOURCE_HEALTH_AUTO_EXPORT: &str = "health_auto_export";

/// Key under which `GarminClient::fetch_daily` lists sub-metrics whose call
/// raised. A `null` value next to it means "Garmin did not answer", not "the
/// day has no such data".
pub const FAILED_KEY: &str = "_failed";

// garmin_intraday.series_type values.
pub const SERIES_STRESS: &str = "stress";
pub const SERIES_BODY_BATTERY: &str = "body_battery";
pub const SERIES_HEART_RATE: &str = "heart_rate";
pub const SERIES_SLEEP_HR: &str = "sleep_hr";
pub const SERIES_SLEEP_SPO2: &str = "sleep_spo2";
pub const SERIES_SLEEP_RESPIRATION: &str = "sleep_respiration";
pub const SERIES_SLEEP_STRESS: &str = "sleep_stress";
pub const SERIES_SLEEP_BB: &str = "sleep_bb";
pub const SERIES_SLEEP_HRV: &str = "sleep_hrv";
pub const SERIES_SLEEP_MOVEMENT: &str = "sleep_movement";

pub const SLEEP_SERIES_TYPES: &[&str] = &[
    SERIES_SLEEP_HR,
    SERIES_SLEEP_SPO2,
    SERIES_SLEEP_RESPIRATION,
    SERIES_SLEEP_STRESS,
    SERIES_SLEEP_BB,
    SERIES_SLEEP_HRV,
    SERIES_SLEEP_MOVEMENT,
];

// garmin_weight_exports.status values.
pub const WEIGHT_EXPORT_PENDING: &str = "pending";
pub const WEIGHT_EXPORT_CHECKING: &str = "checking";
pub const WEIGHT_EXPORT_SENT: &str = "sent";
pub const WEIGHT_EXPORT_MATCHED: &str = "matched";
pub const WEIGHT_EXPORT_FAILED: &str = "failed";
pub const WEIGHT_EXPORT_SKIPPED: &str = "skipped";
pub const WEIGHT_EXPORT_CONFLICT: &str = "conflict";
pub const WEIGHT_EXPORT_UNVERIFIED: &str = "unverified";
pub const WEIGHT_EXPORT_DELETE_PENDING: &str = "delete_pending";
pub const WEIGHT_EXPORT_DELETE_CHECKING: &str = "delete_checking";
pub const WEIGHT_EXPORT_DELETE_FAILED: &str = "delete_failed";
pub const WEIGHT_EXPORT_DELETED: &str = "deleted";

fn require_date(row: &DbRow, col: &str) -> CoreResult<Date> {
    row.opt_date(col)
        .ok_or_else(|| CoreError::Db(format!("missing date column {col}")))
}

fn require_datetime(row: &DbRow, col: &str) -> CoreResult<DateTime> {
    row.opt_datetime(col)
        .ok_or_else(|| CoreError::Db(format!("missing datetime column {col}")))
}

fn opt_dt_value(row: &DbRow, col: &str) -> Option<DateTime> {
    row.opt_datetime(col)
}

/// One wide row of normalized daily Garmin metrics (`garmin_daily`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GarminDaily {
    pub id: i64,
    pub raw_payload_id: Option<i64>,
    pub sleep_seconds: Option<i64>,
    pub sleep_score: Option<i64>,
    pub deep_sleep_seconds: Option<i64>,
    pub light_sleep_seconds: Option<i64>,
    pub rem_sleep_seconds: Option<i64>,
    pub awake_seconds: Option<i64>,
    pub sleep_start: Option<DateTime>,
    pub sleep_end: Option<DateTime>,
    pub awake_count: Option<i64>,
    pub restless_moments: Option<i64>,
    pub avg_sleep_stress: Option<i64>,
    pub avg_sleep_hr: Option<i64>,
    pub spo2_lowest: Option<i64>,
    pub respiration_lowest: Option<f64>,
    pub respiration_highest: Option<f64>,
    pub body_battery_change: Option<i64>,
    pub breathing_disruption: Option<String>,
    pub sleep_need_actual: Option<i64>,
    pub sleep_stages: Option<Value>,
    pub breathing_events: Option<Value>,
    pub resting_hr: Option<i64>,
    pub avg_hr: Option<i64>,
    pub max_hr: Option<i64>,
    pub min_hr: Option<i64>,
    pub hrv_avg: Option<f64>,
    pub hrv_status: Option<String>,
    pub avg_respiration: Option<f64>,
    pub spo2_avg: Option<f64>,
    pub avg_stress: Option<i64>,
    pub max_stress: Option<i64>,
    pub body_battery_high: Option<i64>,
    pub body_battery_low: Option<i64>,
    pub steps: Option<i64>,
    pub floors_climbed: Option<i64>,
    pub active_calories: Option<i64>,
    pub bmr_calories: Option<i64>,
    pub total_calories: Option<i64>,
    pub intensity_minutes_moderate: Option<i64>,
    pub intensity_minutes_vigorous: Option<i64>,
    pub training_readiness: Option<i64>,
    pub vo2max: Option<f64>,
    pub training_status: Option<String>,
    pub acute_load: Option<f64>,
    pub load_ratio: Option<f64>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

impl GarminDaily {
    /// An all-null row for `date` (used by tests and sparse-day construction).
    pub fn new(date: Date) -> Self {
        Self {
            id: 0,
            raw_payload_id: None,
            sleep_seconds: None,
            sleep_score: None,
            deep_sleep_seconds: None,
            light_sleep_seconds: None,
            rem_sleep_seconds: None,
            awake_seconds: None,
            sleep_start: None,
            sleep_end: None,
            awake_count: None,
            restless_moments: None,
            avg_sleep_stress: None,
            avg_sleep_hr: None,
            spo2_lowest: None,
            respiration_lowest: None,
            respiration_highest: None,
            body_battery_change: None,
            breathing_disruption: None,
            sleep_need_actual: None,
            sleep_stages: None,
            breathing_events: None,
            resting_hr: None,
            avg_hr: None,
            max_hr: None,
            min_hr: None,
            hrv_avg: None,
            hrv_status: None,
            avg_respiration: None,
            spo2_avg: None,
            avg_stress: None,
            max_stress: None,
            body_battery_high: None,
            body_battery_low: None,
            steps: None,
            floors_climbed: None,
            active_calories: None,
            bmr_calories: None,
            total_calories: None,
            intensity_minutes_moderate: None,
            intensity_minutes_vigorous: None,
            training_readiness: None,
            vo2max: None,
            training_status: None,
            acute_load: None,
            load_ratio: None,
            date,
            domain: DOMAIN.to_string(),
            source: SOURCE_GARMIN_API.to_string(),
            created_at: None,
            updated_at: None,
        }
    }

    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        Ok(Self {
            id: row.int("id").unwrap_or(0),
            raw_payload_id: row.opt_int("raw_payload_id"),
            sleep_seconds: row.opt_int("sleep_seconds"),
            sleep_score: row.opt_int("sleep_score"),
            deep_sleep_seconds: row.opt_int("deep_sleep_seconds"),
            light_sleep_seconds: row.opt_int("light_sleep_seconds"),
            rem_sleep_seconds: row.opt_int("rem_sleep_seconds"),
            awake_seconds: row.opt_int("awake_seconds"),
            sleep_start: row.opt_datetime("sleep_start"),
            sleep_end: row.opt_datetime("sleep_end"),
            awake_count: row.opt_int("awake_count"),
            restless_moments: row.opt_int("restless_moments"),
            avg_sleep_stress: row.opt_int("avg_sleep_stress"),
            avg_sleep_hr: row.opt_int("avg_sleep_hr"),
            spo2_lowest: row.opt_int("spo2_lowest"),
            respiration_lowest: row.opt_float("respiration_lowest"),
            respiration_highest: row.opt_float("respiration_highest"),
            body_battery_change: row.opt_int("body_battery_change"),
            breathing_disruption: row.opt_str("breathing_disruption"),
            sleep_need_actual: row.opt_int("sleep_need_actual"),
            sleep_stages: row.opt_json("sleep_stages"),
            breathing_events: row.opt_json("breathing_events"),
            resting_hr: row.opt_int("resting_hr"),
            avg_hr: row.opt_int("avg_hr"),
            max_hr: row.opt_int("max_hr"),
            min_hr: row.opt_int("min_hr"),
            hrv_avg: row.opt_float("hrv_avg"),
            hrv_status: row.opt_str("hrv_status"),
            avg_respiration: row.opt_float("avg_respiration"),
            spo2_avg: row.opt_float("spo2_avg"),
            avg_stress: row.opt_int("avg_stress"),
            max_stress: row.opt_int("max_stress"),
            body_battery_high: row.opt_int("body_battery_high"),
            body_battery_low: row.opt_int("body_battery_low"),
            steps: row.opt_int("steps"),
            floors_climbed: row.opt_int("floors_climbed"),
            active_calories: row.opt_int("active_calories"),
            bmr_calories: row.opt_int("bmr_calories"),
            total_calories: row.opt_int("total_calories"),
            intensity_minutes_moderate: row.opt_int("intensity_minutes_moderate"),
            intensity_minutes_vigorous: row.opt_int("intensity_minutes_vigorous"),
            training_readiness: row.opt_int("training_readiness"),
            vo2max: row.opt_float("vo2max"),
            training_status: row.opt_str("training_status"),
            acute_load: row.opt_float("acute_load"),
            load_ratio: row.opt_float("load_ratio"),
            date: require_date(row, "date")?,
            domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
            source: row
                .str("source")
                .unwrap_or_else(|| SOURCE_GARMIN_API.to_string()),
            created_at: opt_dt_value(row, "created_at"),
            updated_at: opt_dt_value(row, "updated_at"),
        })
    }

    /// Value of a named metric column (used by `norms_from`).
    pub fn metric_value(&self, column: &str) -> Option<f64> {
        match column {
            "sleep_score" => self.sleep_score.map(|v| v as f64),
            "hrv_avg" => self.hrv_avg,
            "resting_hr" => self.resting_hr.map(|v| v as f64),
            "avg_stress" => self.avg_stress.map(|v| v as f64),
            "steps" => self.steps.map(|v| v as f64),
            "body_battery_high" => self.body_battery_high.map(|v| v as f64),
            _ => None,
        }
    }

    /// Bare column value used by HAE gap filling / equality checks.
    pub fn column_is_null(&self, column: &str) -> bool {
        match column {
            "steps" => self.steps.is_none(),
            "active_calories" => self.active_calories.is_none(),
            "bmr_calories" => self.bmr_calories.is_none(),
            "resting_hr" => self.resting_hr.is_none(),
            "hrv_avg" => self.hrv_avg.is_none(),
            "avg_respiration" => self.avg_respiration.is_none(),
            "spo2_avg" => self.spo2_avg.is_none(),
            "sleep_seconds" => self.sleep_seconds.is_none(),
            _ => true,
        }
    }
}

/// A normalized Garmin activity (`garmin_activities`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GarminActivity {
    pub id: i64,
    pub external_id: String,
    pub raw_payload_id: Option<i64>,
    pub activity_type: Option<String>,
    pub name: Option<String>,
    pub start_time: Option<DateTime>,
    pub duration_seconds: Option<i64>,
    pub distance_m: Option<f64>,
    pub calories: Option<i64>,
    pub avg_hr: Option<i64>,
    pub max_hr: Option<i64>,
    pub elevation_gain_m: Option<f64>,
    pub avg_power: Option<i64>,
    pub training_effect_aerobic: Option<f64>,
    pub training_effect_anaerobic: Option<f64>,
    pub hr_zone_seconds: Option<Value>,
    pub splits: Option<Value>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

impl GarminActivity {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        Ok(Self {
            id: row.int("id").unwrap_or(0),
            external_id: row.str("external_id").unwrap_or_default(),
            raw_payload_id: row.opt_int("raw_payload_id"),
            activity_type: row.opt_str("activity_type"),
            name: row.opt_str("name"),
            start_time: row.opt_datetime("start_time"),
            duration_seconds: row.opt_int("duration_seconds"),
            distance_m: row.opt_float("distance_m"),
            calories: row.opt_int("calories"),
            avg_hr: row.opt_int("avg_hr"),
            max_hr: row.opt_int("max_hr"),
            elevation_gain_m: row.opt_float("elevation_gain_m"),
            avg_power: row.opt_int("avg_power"),
            training_effect_aerobic: row.opt_float("training_effect_aerobic"),
            training_effect_anaerobic: row.opt_float("training_effect_anaerobic"),
            hr_zone_seconds: row.opt_json("hr_zone_seconds"),
            splits: row.opt_json("splits"),
            date: require_date(row, "date")?,
            domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
            source: row
                .str("source")
                .unwrap_or_else(|| SOURCE_GARMIN_API.to_string()),
            created_at: opt_dt_value(row, "created_at"),
            updated_at: opt_dt_value(row, "updated_at"),
        })
    }
}

/// One intraday sample (`garmin_intraday`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GarminIntraday {
    pub id: i64,
    pub raw_payload_id: Option<i64>,
    pub series_type: String,
    pub ts: DateTime,
    pub value: f64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

impl GarminIntraday {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        Ok(Self {
            id: row.int("id").unwrap_or(0),
            raw_payload_id: row.opt_int("raw_payload_id"),
            series_type: row.str("series_type").unwrap_or_default(),
            ts: require_datetime(row, "ts")?,
            value: row.opt_float("value").unwrap_or(0.0),
            date: require_date(row, "date")?,
            domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
            source: row
                .str("source")
                .unwrap_or_else(|| SOURCE_GARMIN_API.to_string()),
            created_at: opt_dt_value(row, "created_at"),
            updated_at: opt_dt_value(row, "updated_at"),
        })
    }
}

/// One row of the Garmin weight export outbox (`garmin_weight_exports`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GarminWeightExport {
    pub id: i64,
    pub date: Date,
    pub weight_log_id: Option<i64>,
    pub weight_kg: f64,
    pub measured_at: DateTime,
    pub dispatch_timestamp_ms: Option<i64>,
    pub status: String,
    pub attempts: i64,
    pub last_attempt_at: Option<DateTime>,
    pub next_attempt_at: Option<DateTime>,
    pub exported_at: Option<DateTime>,
    pub remote_sample_pk: Option<String>,
    pub remote_weight_kg: Option<f64>,
    pub remote_owned: bool,
    pub last_error: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

impl GarminWeightExport {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        Ok(Self {
            id: row.int("id").unwrap_or(0),
            date: require_date(row, "date")?,
            weight_log_id: row.opt_int("weight_log_id"),
            weight_kg: row.opt_float("weight_kg").unwrap_or(0.0),
            measured_at: require_datetime(row, "measured_at")?,
            dispatch_timestamp_ms: row.opt_int("dispatch_timestamp_ms"),
            status: row
                .str("status")
                .unwrap_or_else(|| WEIGHT_EXPORT_PENDING.to_string()),
            attempts: row.opt_int("attempts").unwrap_or(0),
            last_attempt_at: row.opt_datetime("last_attempt_at"),
            next_attempt_at: row.opt_datetime("next_attempt_at"),
            exported_at: row.opt_datetime("exported_at"),
            remote_sample_pk: row.opt_str("remote_sample_pk"),
            remote_weight_kg: row.opt_float("remote_weight_kg"),
            remote_owned: row.opt_bool("remote_owned").unwrap_or(false),
            last_error: row.opt_str("last_error"),
            created_at: opt_dt_value(row, "created_at"),
            updated_at: opt_dt_value(row, "updated_at"),
        })
    }
}

/// The subset of `weight_logs` the Garmin domain reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeightLogRow {
    pub id: i64,
    pub weight_kg: f64,
    pub date: Date,
    pub source: String,
    pub superseded: bool,
    pub note: Option<String>,
}

impl WeightLogRow {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        Ok(Self {
            id: row.int("id").unwrap_or(0),
            weight_kg: row.opt_float("weight_kg").unwrap_or(0.0),
            date: require_date(row, "date")?,
            source: row.str("source").unwrap_or_else(|| "manual".to_string()),
            superseded: row.opt_bool("superseded").unwrap_or(false),
            note: row.opt_str("note"),
        })
    }
}

/// Sync summary returned by `sync` / `sync_job`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncSummary {
    pub days: i64,
    pub activities: i64,
    pub error: Option<String>,
}

impl SyncSummary {
    pub fn new() -> Self {
        Self {
            days: 0,
            activities: 0,
            error: None,
        }
    }
    pub fn busy() -> Self {
        Self {
            days: 0,
            activities: 0,
            error: Some("busy".to_string()),
        }
    }
}

impl Default for SyncSummary {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of the light pulse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PulseSummary {
    pub steps: Option<i64>,
    pub error: Option<String>,
}

impl PulseSummary {
    pub fn empty(error: Option<&str>) -> Self {
        Self {
            steps: None,
            error: error.map(|s| s.to_string()),
        }
    }
}

/// Result of a Health Auto Export import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HaeImportResult {
    pub dates: usize,
}

/// Result of one weight-export attempt. Matches the Python dict shape:
/// `{status}` for terminal/short-circuit answers, `{status, sent}` for
/// empty/disabled/busy/unconfigured, and `{status, sent, date[, error]}` for an
/// operation on an outbox row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeightExportResult {
    pub status: String,
    pub sent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<Date>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl WeightExportResult {
    pub fn status(status: &str) -> Self {
        Self {
            status: status.to_string(),
            sent: false,
            date: None,
            error: None,
        }
    }
    pub fn sent_status(status: &str, sent: bool, date: Option<Date>) -> Self {
        Self {
            status: status.to_string(),
            sent,
            date,
            error: None,
        }
    }
    pub fn issue(status: &str, date: Date, error: String) -> Self {
        Self {
            status: status.to_string(),
            sent: false,
            date: Some(date),
            error: Some(error),
        }
    }
}

/// Settings-card projection (`get_status`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeightExportStatusView {
    pub enabled: bool,
    pub status: Option<String>,
    pub date: Option<Date>,
    pub weight_kg: Option<f64>,
    pub exported_at: Option<DateTime>,
    pub next_attempt_at: Option<DateTime>,
    pub last_error: Option<String>,
}

/// Personal corridor for one recovery metric (`norms_from`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Norm {
    pub mean: f64,
    pub sd: f64,
    pub lo: f64,
    pub hi: f64,
    pub better: i64,
    pub days: usize,
}

/// One intraday point in the series map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntradayPoint {
    pub ts: String,
    pub value: f64,
}

/// The date-only SQL bind helper: SQLite's `Conn` drops sub-second precision
/// from `SqlVal::DateTime`, which would destroy the millisecond ownership
/// marker on `garmin_weight_exports.measured_at`. On SQLite we store fractional
/// datetimes as text in the same `YYYY-MM-DD HH:MM:SS.ffffff` shape
/// `timeutils::parse_datetime` reads back; Postgres keeps the native type.
pub fn sql_datetime(conn: &vitals_core::db::Conn, dt: DateTime) -> SqlVal {
    if !conn.is_postgres() && dt.subsec_nanosecond() != 0 {
        SqlVal::Text(format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            dt.subsec_nanosecond() / 1_000
        ))
    } else {
        SqlVal::DateTime(dt)
    }
}

/// Parse a stored datetime string from a DbRow if present (kept for callers).
pub fn parse_row_datetime(row: &DbRow, col: &str) -> Option<DateTime> {
    row.opt_datetime(col)
        .or_else(|| row.opt_str(col).and_then(|s| parse_datetime(&s)))
}
