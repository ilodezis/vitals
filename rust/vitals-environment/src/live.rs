//! The station's state right now: latest reading, zone, trend and liveness.
//!
//! The latest reading is served from Redis when the poller has put it there
//! (the screen asks every few seconds and shouldn't need the database for it)
//! and from the newest stored sample otherwise — a restart or a flushed cache
//! must not blank the screen. The trend always comes from stored samples, since
//! it needs the last fifteen minutes.
//!
//! Ported from `vitals/services/environment/live.py`.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, Value};

use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::timeutils::{as_utc, now_utc};
use vitals_core::CoreResult;
use vitals_runtime::RedisHandle;

use crate::config;
use crate::settings::{self as env_settings, EnvSettings};
use crate::stats::{slope_per_hour, SNAPSHOT_INTERVAL_S};
use crate::types::{
    LiveNow, LiveState, LiveStation, STATUS_NEVER, STATUS_OFFLINE, STATUS_ONLINE, STATUS_STALE,
    ZONE_BAD, ZONE_GOOD, ZONE_NONE, ZONE_OK, ZONE_WARN,
};
use crate::util::py_round;

pub use crate::state::{live_key, station_key, LIVE_TTL_S};

// A station that has been quiet this long is "offline" rather than "stale".
pub const STALE_LIMIT_S: f64 = 300.0;
pub const TREND_WINDOW_MINUTES: i64 = 15;
pub const TREND_MIN_POINTS: usize = 6;
// The trend is a statement about right now: if the newest reading is older than
// this, there is no trend to report.
pub const TREND_MAX_AGE_S: f64 = 120.0;

/// Cache the newest reading. Best-effort: a Redis hiccup must never fail a poll.
pub async fn publish_live(redis: Option<&RedisHandle>, station_id: &str, payload: &Value) {
    let Some(redis) = redis else { return };
    let encoded = payload.to_string();
    if !redis
        .set_ex(&live_key(station_id), &encoded, LIVE_TTL_S)
        .await
    {
        tracing::warn!("environment: could not cache the live reading");
    }
}

/// good < ok_max <= ok < warn <= warn < bad <= bad.
pub fn co2_zone(co2: Option<f64>, cfg: &EnvSettings) -> String {
    let Some(co2) = co2 else {
        return ZONE_NONE.to_string();
    };
    if co2 < cfg.co2_ok_max as f64 {
        return ZONE_GOOD.to_string();
    }
    if co2 < cfg.co2_warn as f64 {
        return ZONE_OK.to_string();
    }
    if co2 < cfg.co2_bad as f64 {
        return ZONE_WARN.to_string();
    }
    ZONE_BAD.to_string()
}

/// Online while the newest snapshot is at most three poll intervals old —
/// counted against the station's own 10 s cadence when polling is faster, since
/// polling every 5 s still only finds a new snapshot every 10 s. Stale up to
/// five minutes, offline beyond.
pub fn station_status(age_s: f64, poll_seconds: i64) -> String {
    let online_limit = 3.0 * (poll_seconds as f64).max(SNAPSHOT_INTERVAL_S);
    if age_s <= online_limit {
        return STATUS_ONLINE.to_string();
    }
    if age_s <= STALE_LIMIT_S {
        return STATUS_STALE.to_string();
    }
    STATUS_OFFLINE.to_string()
}

/// The cache payload of a stored sample (same fields as the poller publishes).
pub fn from_row(row: &vitals_core::DbRow) -> Value {
    let extra = row.opt_json("extra").unwrap_or(Value::Null);
    let mut map = Map::new();
    map.insert(
        "ts".into(),
        row.datetime("ts")
            .map(|d| Value::String(crate::util::python_iso(as_utc(d))))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "received_at".into(),
        row.datetime("received_at")
            .map(|d| Value::String(crate::util::python_iso(as_utc(d))))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "boot".into(),
        row.opt_str("boot_id")
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    map.insert(
        "seq".into(),
        row.opt_int("seq").map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "co2_ppm".into(),
        row.opt_int("co2_ppm")
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    map.insert(
        "temperature_c".into(),
        row.opt_float("temperature_c")
            .map(|v| serde_json::json!(v))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "humidity_pct".into(),
        row.opt_float("humidity_pct")
            .map(|v| serde_json::json!(v))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "lux".into(),
        row.opt_float("lux_avg")
            .map(|v| serde_json::json!(v))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "rssi".into(),
        extra.get("rssi").cloned().unwrap_or(Value::Null),
    );
    map.insert("fw".into(), extra.get("fw").cloned().unwrap_or(Value::Null));
    Value::Object(map)
}

pub async fn cached_reading(redis: Option<&RedisHandle>, station_id: &str) -> Option<Value> {
    let redis = redis?;
    let raw = match redis.get(&live_key(station_id)).await {
        Some(raw) => raw,
        None => return None,
    };
    let data: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!("environment: live cache unreadable; reading the database: {err}");
            return None;
        }
    };
    if let Value::Object(map) = &data {
        if let Some(received) = map.get("received_at").and_then(Value::as_str) {
            if crate::util::parse_utc(received).is_some() {
                return Some(data);
            }
        }
        tracing::warn!("environment: live cache has invalid received_at; reading the database");
    }
    None
}

async fn latest(conn: &mut Conn, station_id: &str) -> CoreResult<Option<Value>> {
    let row = conn
        .query_one(
            "SELECT * FROM environment_samples WHERE station_id = ? ORDER BY ts DESC LIMIT 1",
            vitals_core::params![station_id],
        )
        .await?;
    Ok(row.as_ref().map(from_row))
}

/// ppm per hour over the last 15 minutes (least squares), or `None` without at
/// least six readings, the newest of them recent.
pub async fn co2_trend(
    conn: &mut Conn,
    station_id: &str,
    now: Timestamp,
) -> CoreResult<Option<f64>> {
    let rows = conn
        .query_all(
            "SELECT ts, co2_ppm FROM environment_samples WHERE station_id = ? \
             AND ts >= ? AND ts <= ? AND co2_ppm IS NOT NULL ORDER BY ts",
            vitals_core::params![
                station_id,
                TimeZone::UTC.to_datetime(now - SignedDuration::from_mins(TREND_WINDOW_MINUTES)),
                TimeZone::UTC.to_datetime(now)
            ],
        )
        .await?;
    let points: Vec<(Timestamp, f64)> = rows
        .iter()
        .filter_map(|row| {
            let ts = as_utc(row.datetime("ts")?);
            let co2 = row.opt_int("co2_ppm")? as f64;
            Some((ts, co2))
        })
        .collect();
    if points.len() < TREND_MIN_POINTS {
        return Ok(None);
    }
    let newest = points[points.len() - 1].0;
    if (now - newest).as_millis() as f64 / 1000.0 > TREND_MAX_AGE_S {
        return Ok(None);
    }
    Ok(slope_per_hour(&points).map(|slope| py_round(slope, 1)))
}

/// The live state, or `None` while the station has never reported.
pub async fn get_live(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    now: Option<Timestamp>,
    station_id: Option<&str>,
) -> CoreResult<Option<LiveState>> {
    let now = now.unwrap_or_else(now_utc);
    let station_id = config::resolve_station(station_id);

    let reading = match cached_reading(redis, &station_id).await {
        Some(cached) => Some(cached),
        None => latest(conn, &station_id).await?,
    };
    let Some(reading) = reading else {
        return Ok(None);
    };

    let cfg = env_settings::get_settings(conn).await;
    let received_text = reading
        .get("received_at")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            vitals_core::CoreError::Internal("environment reading has no received_at".to_string())
        })?;
    let received = crate::util::parse_utc(received_text).ok_or_else(|| {
        vitals_core::CoreError::Internal(format!(
            "environment reading has an invalid received_at: {received_text}"
        ))
    })?;
    let age_s = ((now - received).as_millis() as f64 / 1000.0)
        .max(0.0)
        .trunc() as i64;
    let status = station_status(age_s as f64, config::poll_seconds());

    let co2 = json_number(&reading, "co2_ppm");
    Ok(Some(LiveState {
        station: LiveStation {
            status,
            last_seen_at: Some(received),
            age_s: Some(age_s),
            rssi: strict_int(&reading, "rssi"),
            fw: reading
                .get("fw")
                .and_then(Value::as_str)
                .map(|s| s.to_string()),
        },
        now: LiveNow {
            co2_ppm: co2.map(|v| v.round_ties_even() as i64),
            temperature_c: json_number(&reading, "temperature_c"),
            humidity_pct: json_number(&reading, "humidity_pct"),
            lux: json_number(&reading, "lux"),
            co2_zone: co2_zone(co2, &cfg),
            co2_trend_ppm_per_h: co2_trend(conn, &station_id, now).await?,
        },
    }))
}

fn json_number(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn strict_int(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| {
        if v.is_i64() || v.is_u64() {
            v.as_i64()
        } else {
            None
        }
    })
}

/// The status a station has when nothing has ever been heard from it.
pub fn never_status() -> &'static str {
    STATUS_NEVER
}
