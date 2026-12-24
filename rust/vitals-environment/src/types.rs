//! Result shapes of the environment service layer.
//!
//! Ported from `vitals/services/environment/types.py`: plain structs with a
//! `to_dict()` that yields JSON-ready values (datetimes as ISO-8601 UTC
//! strings). The REST layer validates that dict into its schema, the MCP tools
//! and the exports serialize it as is.

use jiff::civil::Date;
use jiff::Timestamp;
use serde_json::{json, Map, Value};

use crate::util::python_iso;

// Station status, from the age of the latest snapshot (see `live`).
pub const STATUS_ONLINE: &str = "online";
pub const STATUS_STALE: &str = "stale";
pub const STATUS_OFFLINE: &str = "offline";
pub const STATUS_NEVER: &str = "never";

// CO2 comfort zones (`none` = no reading).
pub const ZONE_GOOD: &str = "good";
pub const ZONE_OK: &str = "ok";
pub const ZONE_WARN: &str = "warn";
pub const ZONE_BAD: &str = "bad";
pub const ZONE_NONE: &str = "none";

pub const RESOLUTION_RAW: &str = "raw";
pub const RESOLUTION_MINUTE: &str = "minute";
pub const RESOLUTION_HOUR: &str = "hour";

/// The three chart resolutions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Raw,
    Minute,
    Hour,
}

impl Resolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Raw => RESOLUTION_RAW,
            Resolution::Minute => RESOLUTION_MINUTE,
            Resolution::Hour => RESOLUTION_HOUR,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            RESOLUTION_RAW => Some(Resolution::Raw),
            RESOLUTION_MINUTE => Some(Resolution::Minute),
            RESOLUTION_HOUR => Some(Resolution::Hour),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveStation {
    pub status: String,
    pub last_seen_at: Option<Timestamp>,
    pub age_s: Option<i64>,
    pub rssi: Option<i64>,
    pub fw: Option<String>,
}

impl Default for LiveStation {
    fn default() -> Self {
        Self {
            status: STATUS_NEVER.to_string(),
            last_seen_at: None,
            age_s: None,
            rssi: None,
            fw: None,
        }
    }
}

impl LiveStation {
    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("status".into(), Value::String(self.status.clone()));
        map.insert(
            "last_seen_at".into(),
            match self.last_seen_at {
                Some(dt) => Value::String(python_iso(dt)),
                None => Value::Null,
            },
        );
        map.insert(
            "age_s".into(),
            self.age_s.map(Value::from).unwrap_or(Value::Null),
        );
        map.insert(
            "rssi".into(),
            self.rssi.map(Value::from).unwrap_or(Value::Null),
        );
        map.insert(
            "fw".into(),
            self.fw.clone().map(Value::String).unwrap_or(Value::Null),
        );
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveNow {
    pub co2_ppm: Option<i64>,
    pub temperature_c: Option<f64>,
    pub humidity_pct: Option<f64>,
    pub lux: Option<f64>,
    pub co2_zone: String,
    /// ppm per hour, from the last 15 minutes; `None` until there are enough points.
    pub co2_trend_ppm_per_h: Option<f64>,
}

impl Default for LiveNow {
    fn default() -> Self {
        Self {
            co2_ppm: None,
            temperature_c: None,
            humidity_pct: None,
            lux: None,
            co2_zone: ZONE_NONE.to_string(),
            co2_trend_ppm_per_h: None,
        }
    }
}

fn opt_f64(v: Option<f64>) -> Value {
    v.map(|x| json!(x)).unwrap_or(Value::Null)
}

impl LiveNow {
    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "co2_ppm".into(),
            self.co2_ppm.map(Value::from).unwrap_or(Value::Null),
        );
        map.insert("temperature_c".into(), opt_f64(self.temperature_c));
        map.insert("humidity_pct".into(), opt_f64(self.humidity_pct));
        map.insert("lux".into(), opt_f64(self.lux));
        map.insert("co2_zone".into(), Value::String(self.co2_zone.clone()));
        map.insert(
            "co2_trend_ppm_per_h".into(),
            opt_f64(self.co2_trend_ppm_per_h),
        );
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LiveState {
    pub station: LiveStation,
    pub now: LiveNow,
}

impl LiveState {
    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("station".into(), self.station.to_dict());
        map.insert("now".into(), self.now.to_dict());
        Value::Object(map)
    }
}

/// One chart point. For `minute` and `hour` the values are means; an `hour`
/// point also carries the hour's CO2 extremes.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub ts: Timestamp,
    pub co2_ppm: Option<f64>,
    pub temperature_c: Option<f64>,
    pub humidity_pct: Option<f64>,
    pub lux: Option<f64>,
    pub co2_max: Option<f64>,
    pub co2_min: Option<f64>,
}

impl Point {
    pub fn new(ts: Timestamp) -> Self {
        Self {
            ts,
            co2_ppm: None,
            temperature_c: None,
            humidity_pct: None,
            lux: None,
            co2_max: None,
            co2_min: None,
        }
    }

    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("ts".into(), Value::String(python_iso(self.ts)));
        map.insert("co2_ppm".into(), opt_f64(self.co2_ppm));
        map.insert("temperature_c".into(), opt_f64(self.temperature_c));
        map.insert("humidity_pct".into(), opt_f64(self.humidity_pct));
        map.insert("lux".into(), opt_f64(self.lux));
        map.insert("co2_max".into(), opt_f64(self.co2_max));
        map.insert("co2_min".into(), opt_f64(self.co2_min));
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub start: Timestamp,
    pub end: Timestamp,
    /// Where a night's window came from: `sleep` or `clock` (None for anything
    /// that is not a night).
    pub basis: Option<String>,
}

impl Window {
    pub fn new(start: Timestamp, end: Timestamp) -> Self {
        Self {
            start,
            end,
            basis: None,
        }
    }

    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("start".into(), Value::String(python_iso(self.start)));
        map.insert("end".into(), Value::String(python_iso(self.end)));
        map.insert(
            "basis".into(),
            self.basis.clone().map(Value::String).unwrap_or(Value::Null),
        );
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Co2Stats {
    pub median: Option<f64>,
    pub p90: Option<f64>,
    pub max: Option<f64>,
    pub minutes_above_warn: f64,
    pub minutes_above_bad: f64,
}

impl Co2Stats {
    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("median".into(), opt_f64(self.median));
        map.insert("p90".into(), opt_f64(self.p90));
        map.insert("max".into(), opt_f64(self.max));
        map.insert("minutes_above_warn".into(), json!(self.minutes_above_warn));
        map.insert("minutes_above_bad".into(), json!(self.minutes_above_bad));
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RangeStats {
    pub min: Option<f64>,
    pub mean: Option<f64>,
    pub max: Option<f64>,
}

impl RangeStats {
    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("min".into(), opt_f64(self.min));
        map.insert("mean".into(), opt_f64(self.mean));
        map.insert("max".into(), opt_f64(self.max));
        Value::Object(map)
    }
}

/// What a stretch of time looked like: the night window of a date, or its
/// whole calendar day.
#[derive(Debug, Clone, PartialEq)]
pub struct PeriodSummary {
    pub date: Date,
    pub window: Window,
    pub samples: i64,
    pub coverage_pct: f64,
    pub co2: Co2Stats,
    pub temperature: RangeStats,
    pub humidity: RangeStats,
}

impl PeriodSummary {
    pub fn new(date: Date, window: Window) -> Self {
        Self {
            date,
            window,
            samples: 0,
            coverage_pct: 0.0,
            co2: Co2Stats::default(),
            temperature: RangeStats::default(),
            humidity: RangeStats::default(),
        }
    }

    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "date".into(),
            Value::String(self.date.strftime("%Y-%m-%d").to_string()),
        );
        map.insert("window".into(), self.window.to_dict());
        map.insert("samples".into(), json!(self.samples));
        map.insert("coverage_pct".into(), json!(self.coverage_pct));
        map.insert("co2".into(), self.co2.to_dict());
        map.insert("temperature".into(), self.temperature.to_dict());
        map.insert("humidity".into(), self.humidity.to_dict());
        Value::Object(map)
    }
}

pub type NightSummary = PeriodSummary;
pub type DaySummary = PeriodSummary;
