//! Pulling snapshots from the station into `environment_samples`.
//!
//! One poll = one HTTP request, one validated snapshot, at most one new row.
//! The row is keyed by `(station_id, boot_id, seq)` and written with
//! `ON CONFLICT DO NOTHING`, so asking twice for the same snapshot — which a
//! 10 s poll against a 10 s station does all the time — changes nothing. After
//! a station reboot the random `boot` differs, so a restarted counter never
//! collides with old rows.
//!
//! `poll_once` never raises for a station problem: a failure is recorded (Redis
//! status, a growing pause) and reported as `PollOutcome::Error`. Only a bug —
//! not a dead station — propagates to the scheduler's own failure alert.
//!
//! Ported from `vitals/services/environment/ingest.py`.

use async_trait::async_trait;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde_json::{Map, Value};

use vitals_core::db::{Conn, SqlVal};
use vitals_core::timeutils::{now_utc, to_local_naive};
use vitals_core::CoreResult;
pub use vitals_integrations::esphome::{
    StationClient, StationError, StationSnapshot, BAD_STATUS, NOT_CONFIGURED, UNAUTHORIZED,
    UNREACHABLE,
};
use vitals_settings::modules_service;

use crate::config;
use crate::live::{self, station_key};
use crate::settings::MODULE_KEY;
use crate::state;

/// The station's clock before SNTP sync reads 0 (the client turns that into
/// `None`); a board without a battery clock can also come up on a 1970 date.
/// Anything before this is "no real time".
pub const MIN_VALID_EPOCH: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z
/// A device timestamp this far from the moment Vitals received it cannot be
/// right (the poll lag is seconds); the sample is filed under receipt time.
pub const MAX_CLOCK_SKEW_S: i64 = 600;

/// Identical CO2, temperature and humidity for this long while the counter
/// keeps running means a frozen sensor.
pub const FROZEN_AFTER_S: f64 = 30.0 * 60.0;

/// Pause between polls after consecutive failures: one interval, doubling,
/// capped.
pub const MAX_BACKOFF_S: i64 = 300;

// `environment_samples.quality` — a bit mask. 0 = a clean reading.
pub const Q_MISSING: i64 = 1;
pub const Q_OUT_OF_RANGE: i64 = 2;
pub const Q_STALE: i64 = 4;
pub const Q_CLOCK_UNSYNCED: i64 = 8;

pub const TIME_DEVICE: &str = "device";
pub const TIME_RECEIVED: &str = "received";
pub const DOMAIN: &str = "environment";
pub const SOURCE_ESPHOME: &str = "esphome";

// Plausible-range guard (`environment_samples` columns are NULLed outside it).
pub const CO2_RANGE: (i64, i64) = (0, 10_000);
pub const HUMIDITY_RANGE: (f64, f64) = (0.0, 100.0);
pub const TEMPERATURE_RANGE: (f64, f64) = (-20.0, 60.0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    Inserted,
    Duplicate,
    Error,
}

impl PollOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            PollOutcome::Inserted => "inserted",
            PollOutcome::Duplicate => "duplicate",
            PollOutcome::Error => "error",
        }
    }
}

/// A validated snapshot source. `StationClient` is the production
/// implementation; tests inject a scripted one.
#[async_trait]
pub trait SnapshotSource: Send + Sync {
    async fn snapshot(&self) -> Result<StationSnapshot, StationError>;
}

#[async_trait]
impl SnapshotSource for StationClient {
    async fn snapshot(&self) -> Result<StationSnapshot, StationError> {
        StationClient::snapshot(self).await
    }
}

/// The configured station, or `None` when no address is set.
pub fn client_from_config() -> Result<Option<StationClient>, StationError> {
    let url = config::station_url();
    if url.is_empty() {
        return Ok(None);
    }
    StationClient::new(&url, &config::station_user(), &config::station_password()).map(Some)
}

/// A validated snapshot -> the column values of its `environment_samples` row.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleValues {
    pub date: Date,
    pub station_id: String,
    pub boot_id: String,
    pub seq: i64,
    pub ts: Timestamp,
    pub received_at: Timestamp,
    pub time_basis: String,
    pub co2_ppm: Option<i64>,
    pub temperature_c: Option<f64>,
    pub humidity_pct: Option<f64>,
    pub lux_avg: Option<f64>,
    pub lux_max: Option<f64>,
    pub quality: i64,
    pub extra: Option<Value>,
}

impl SampleValues {
    /// The Python `build_row` dict (test/JSON shape).
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "date".into(),
            Value::String(self.date.strftime("%Y-%m-%d").to_string()),
        );
        map.insert("domain".into(), Value::String(DOMAIN.to_string()));
        map.insert("source".into(), Value::String(SOURCE_ESPHOME.to_string()));
        map.insert("station_id".into(), Value::String(self.station_id.clone()));
        map.insert("boot_id".into(), Value::String(self.boot_id.clone()));
        map.insert("seq".into(), Value::from(self.seq));
        map.insert("ts".into(), Value::String(crate::util::python_iso(self.ts)));
        map.insert(
            "received_at".into(),
            Value::String(crate::util::python_iso(self.received_at)),
        );
        map.insert("time_basis".into(), Value::String(self.time_basis.clone()));
        map.insert(
            "co2_ppm".into(),
            self.co2_ppm.map(Value::from).unwrap_or(Value::Null),
        );
        map.insert(
            "temperature_c".into(),
            self.temperature_c
                .map(|v| serde_json::json!(v))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "humidity_pct".into(),
            self.humidity_pct
                .map(|v| serde_json::json!(v))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "lux_avg".into(),
            self.lux_avg
                .map(|v| serde_json::json!(v))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "lux_max".into(),
            self.lux_max
                .map(|v| serde_json::json!(v))
                .unwrap_or(Value::Null),
        );
        map.insert("quality".into(), Value::from(self.quality));
        map.insert("extra".into(), self.extra.clone().unwrap_or(Value::Null));
        Value::Object(map)
    }
}

/// Check one reading against its plausible range, recording an out-of-range
/// original (Python's nested `reading()` helper).
fn checked_reading(
    name: &str,
    value: Option<f64>,
    bounds: (f64, f64),
    out_of_range: &mut Map<String, Value>,
) -> Option<f64> {
    let value = value?;
    if value < bounds.0 || value > bounds.1 {
        out_of_range.insert(name.to_string(), serde_json::json!(value));
        return None;
    }
    Some(value)
}

/// A validated snapshot -> the column values of its row.
pub fn build_row(
    snap: &StationSnapshot,
    station_id: &str,
    received_at: Timestamp,
    frozen: bool,
) -> SampleValues {
    let mut quality = 0_i64;
    let mut extra: Map<String, Value> = snap.extra.clone();

    // Time: the station's own clock when it has one and it agrees with ours.
    let mut ts = received_at;
    let mut basis = TIME_RECEIVED;
    if let Some(device_epoch) = snap.t {
        if device_epoch >= MIN_VALID_EPOCH {
            if let Ok(device_ts) = Timestamp::from_second(device_epoch) {
                let skew = (device_ts - received_at).as_millis().abs() as f64 / 1000.0;
                if skew <= MAX_CLOCK_SKEW_S as f64 {
                    ts = device_ts;
                    basis = TIME_DEVICE;
                } else {
                    extra.insert("t".into(), Value::from(device_epoch));
                }
            }
        }
    }
    if basis == TIME_RECEIVED {
        quality |= Q_CLOCK_UNSYNCED;
    }

    // Readings: a missing sensor stays NULL (never zero); an impossible value
    // is NULLed too, with the original kept so nothing is lost.
    let mut out_of_range = Map::new();
    let co2 = match snap.co2 {
        Some(value) => {
            if value < CO2_RANGE.0 || value > CO2_RANGE.1 {
                out_of_range.insert("co2".to_string(), Value::from(value));
                None
            } else {
                Some(value)
            }
        }
        None => None,
    };
    let temp = checked_reading("temp", snap.temp, TEMPERATURE_RANGE, &mut out_of_range);
    let rh = checked_reading("rh", snap.rh, HUMIDITY_RANGE, &mut out_of_range);
    if !out_of_range.is_empty() {
        quality |= Q_OUT_OF_RANGE;
        extra.insert("out_of_range".into(), Value::Object(out_of_range));
    }
    if snap.co2.is_none() || snap.temp.is_none() || snap.rh.is_none() {
        quality |= Q_MISSING;
    }
    if frozen {
        quality |= Q_STALE;
    }

    let lux_max = match extra.remove("lux_max") {
        Some(Value::Number(number)) => number.as_f64(),
        _ => None,
    };

    SampleValues {
        date: to_local_naive(Some(ts))
            .map(|d| d.date())
            .unwrap_or_else(|| TimeZone::UTC.to_datetime(ts).date()),
        station_id: station_id.to_string(),
        boot_id: snap.boot.clone(),
        seq: snap.seq,
        ts,
        received_at,
        time_basis: basis.to_string(),
        co2_ppm: co2,
        temperature_c: temp,
        humidity_pct: rh,
        lux_avg: snap.lux,
        lux_max,
        quality,
        extra: if extra.is_empty() {
            None
        } else {
            Some(Value::Object(extra))
        },
    }
}

/// `INSERT … ON CONFLICT DO NOTHING`; true when a row was written.
async fn insert_ignoring_duplicates(conn: &mut Conn, values: &SampleValues) -> CoreResult<bool> {
    if crate::archive::contains(conn, values).await? {
        return Ok(false);
    }
    let affected = conn
        .execute(
            "INSERT INTO environment_samples \
             (station_id, boot_id, seq, ts, received_at, time_basis, co2_ppm, temperature_c, \
              humidity_pct, lux_avg, lux_max, quality, extra, date, domain, source) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (station_id, boot_id, seq) DO NOTHING",
            vec![
                values.station_id.as_str().into(),
                values.boot_id.as_str().into(),
                SqlVal::Int(values.seq),
                SqlVal::DateTime(TimeZone::UTC.to_datetime(values.ts)),
                SqlVal::DateTime(TimeZone::UTC.to_datetime(values.received_at)),
                values.time_basis.as_str().into(),
                SqlVal::int_opt(values.co2_ppm),
                SqlVal::float_opt(values.temperature_c),
                SqlVal::float_opt(values.humidity_pct),
                SqlVal::float_opt(values.lux_avg),
                SqlVal::float_opt(values.lux_max),
                SqlVal::Int(values.quality),
                SqlVal::json_opt(values.extra.clone()),
                SqlVal::Date(values.date),
                DOMAIN.into(),
                SOURCE_ESPHOME.into(),
            ],
        )
        .await?;
    Ok(affected > 0)
}

// ── Redis bookkeeping (best-effort throughout) ────────────────────────────────

fn py_float_str(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// Has the same CO2 + temperature + humidity been reported for 30 minutes?
async fn frozen(
    redis: Option<&vitals_runtime::RedisHandle>,
    station_id: &str,
    snap: &StationSnapshot,
    now: Timestamp,
) -> bool {
    if redis.is_none() {
        return false;
    }
    let (Some(co2), Some(temp), Some(rh)) = (snap.co2, snap.temp, snap.rh) else {
        return false;
    };
    let fingerprint = format!("{}|{}|{}", co2, py_float_str(temp), py_float_str(rh));
    let state_fields = state::hgetall(redis, station_id).await;
    let stored_fp = state_fields
        .get("frozen_fp")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let since = state_fields
        .get("frozen_since")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if stored_fp != fingerprint || since.is_empty() {
        state::hset(
            redis,
            station_id,
            &[
                ("frozen_fp", Some(fingerprint)),
                (
                    "frozen_since",
                    Some(format!("{}", now.as_microsecond() as f64 / 1_000_000.0)),
                ),
            ],
        )
        .await;
        return false;
    }
    match since.parse::<f64>() {
        Ok(since) => now.as_microsecond() as f64 / 1_000_000.0 - since >= FROZEN_AFTER_S,
        Err(_) => false,
    }
}

async fn record_success(
    redis: Option<&vitals_runtime::RedisHandle>,
    station_id: &str,
    snap: &StationSnapshot,
    now: Timestamp,
) {
    state::hset(
        redis,
        station_id,
        &[
            ("last_ok_at", Some(crate::util::python_iso(now))),
            ("last_error", Some(String::new())),
            ("fail_count", Some("0".to_string())),
            ("retry_at", Some(String::new())),
            ("boot", Some(snap.boot.clone())),
            ("seq_head", Some(snap.seq.to_string())),
        ],
    )
    .await;
}

async fn record_failure(
    redis: Option<&vitals_runtime::RedisHandle>,
    station_id: &str,
    error: &StationError,
    now: Timestamp,
    poll_seconds: i64,
) {
    if redis.is_none() {
        return;
    }
    let state_fields = state::hgetall(redis, station_id).await;
    let fails = state_fields
        .get("fail_count")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
        + 1;
    let exponent = (fails - 1).min(10) as u32;
    let pause = (poll_seconds * 2_i64.pow(exponent)).min(MAX_BACKOFF_S);
    state::hset(
        redis,
        station_id,
        &[
            ("last_error", Some(error.code.clone())),
            ("last_error_at", Some(crate::util::python_iso(now))),
            ("fail_count", Some(fails.to_string())),
            (
                "retry_at",
                Some(format!(
                    "{}",
                    now.as_microsecond() as f64 / 1_000_000.0 + pause as f64
                )),
            ),
        ],
    )
    .await;
}

/// Ask the station for a snapshot and store it. Executes the insert; the caller
/// commits.
pub async fn poll_once(
    conn: &mut Conn,
    source: &dyn SnapshotSource,
    redis: Option<&vitals_runtime::RedisHandle>,
    now: Option<Timestamp>,
    station_id: Option<&str>,
) -> CoreResult<PollOutcome> {
    let now = now.unwrap_or_else(now_utc);
    let station_id = config::resolve_station(station_id);

    let snap = match source.snapshot().await {
        Ok(snap) => snap,
        Err(err) => {
            tracing::warn!("environment: poll failed ({})", err.code);
            record_failure(redis, &station_id, &err, now, config::poll_seconds()).await;
            return Ok(PollOutcome::Error);
        }
    };

    let frozen = frozen(redis, &station_id, &snap, now).await;
    let values = build_row(&snap, &station_id, now, frozen);
    let inserted = insert_ignoring_duplicates(conn, &values).await?;
    record_success(redis, &station_id, &snap, now).await;
    if !inserted {
        return Ok(PollOutcome::Duplicate);
    }

    publish_if_newer(redis, &station_id, &values, &snap).await;
    Ok(PollOutcome::Inserted)
}

/// Refresh the live cache — unless it already holds a newer reading (a late or
/// replayed snapshot must not roll the screen back).
async fn publish_if_newer(
    redis: Option<&vitals_runtime::RedisHandle>,
    station_id: &str,
    values: &SampleValues,
    snap: &StationSnapshot,
) {
    let Some(redis) = redis else { return };
    let new_ts = crate::util::python_iso(values.ts);
    if let Some(cached) = live::cached_reading(Some(redis), station_id).await {
        if let Some(cached_dt) = cached
            .get("ts")
            .and_then(Value::as_str)
            .and_then(crate::util::parse_utc)
        {
            if cached_dt > values.ts {
                return;
            }
        }
    }
    let extra = snap.extra.clone();
    let mut payload = Map::new();
    payload.insert("ts".into(), Value::String(new_ts));
    payload.insert(
        "received_at".into(),
        Value::String(crate::util::python_iso(values.received_at)),
    );
    payload.insert("boot".into(), Value::String(values.boot_id.clone()));
    payload.insert("seq".into(), Value::from(values.seq));
    payload.insert(
        "co2_ppm".into(),
        values.co2_ppm.map(Value::from).unwrap_or(Value::Null),
    );
    payload.insert(
        "temperature_c".into(),
        values
            .temperature_c
            .map(|v| serde_json::json!(v))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "humidity_pct".into(),
        values
            .humidity_pct
            .map(|v| serde_json::json!(v))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "lux".into(),
        values
            .lux_avg
            .map(|v| serde_json::json!(v))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "rssi".into(),
        extra.get("rssi").cloned().unwrap_or(Value::Null),
    );
    payload.insert("fw".into(), extra.get("fw").cloned().unwrap_or(Value::Null));
    live::publish_live(Some(redis), station_id, &Value::Object(payload)).await;
}

// ── Scheduler / API entry points ──────────────────────────────────────────────

/// The recorded retry instant (epoch seconds, 0 when none).
pub async fn retry_at(redis: Option<&vitals_runtime::RedisHandle>, station_id: &str) -> f64 {
    state::hget(redis, station_id, "retry_at")
        .await
        .and_then(|raw| raw.parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// One scheduled poll, without the commit: returns `None` when it sat out.
pub async fn poll_job_with(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
    station_url: &str,
    station_id: &str,
    source: &dyn SnapshotSource,
    now: Option<Timestamp>,
) -> CoreResult<Option<PollOutcome>> {
    if station_url.is_empty() {
        return Ok(None);
    }
    let enabled = modules_service::get_enabled_modules(conn, redis).await;
    if !enabled.get(MODULE_KEY).copied().unwrap_or(false) {
        return Ok(None);
    }
    let now = now.unwrap_or_else(now_utc);
    if retry_at(redis, station_id).await > now.as_microsecond() as f64 / 1_000_000.0 {
        return Ok(None);
    }
    Ok(Some(
        poll_once(conn, source, redis, Some(now), Some(station_id)).await?,
    ))
}

/// One scheduled poll. Does nothing — not one request — without a configured
/// station or with the module off, and sits out the growing pause after
/// failures. The HTTP call runs with no database connection or transaction open.
pub async fn environment_poll_job(state: &vitals_runtime::AppState) -> CoreResult<()> {
    let station_url = config::station_url();
    if station_url.is_empty() {
        return Ok(());
    }
    let station_id = config::station_id();
    let enabled = {
        let mut conn = state.db.acquire().await?;
        let modules = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
        modules.get(MODULE_KEY).copied().unwrap_or(false)
    };
    if !enabled {
        return Ok(());
    }
    let now = now_utc();
    if retry_at(Some(&state.redis), &station_id).await > now.as_microsecond() as f64 / 1_000_000.0 {
        return Ok(());
    }
    let Some(client) = client_from_config()
        .map_err(|err| vitals_core::CoreError::Validation(format!("environment station: {err}")))?
    else {
        return Ok(());
    };

    let snap = match client.snapshot().await {
        Ok(snap) => snap,
        Err(err) => {
            tracing::warn!("environment: poll failed ({})", err.code);
            record_failure(
                Some(&state.redis),
                &station_id,
                &err,
                now,
                config::poll_seconds(),
            )
            .await;
            return Ok(());
        }
    };

    let is_frozen = frozen(Some(&state.redis), &station_id, &snap, now).await;
    let values = build_row(&snap, &station_id, now, is_frozen);

    let mut conn = state.db.acquire().await?;
    conn.begin().await?;
    let inserted = match insert_ignoring_duplicates(&mut conn, &values).await {
        Ok(inserted) => inserted,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(err);
        }
    };
    conn.commit().await?;

    record_success(Some(&state.redis), &station_id, &snap, now).await;
    if inserted {
        publish_if_newer(Some(&state.redis), &station_id, &values, &snap).await;
    }
    Ok(())
}

/// Poll right now, ignoring any pause, and say how it went — the "check the
/// connection" button. `error` is a stable code (see `esphome`).
pub async fn check_station(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
) -> CoreResult<Value> {
    let client = match client_from_config() {
        Ok(Some(client)) => client,
        Ok(None) => {
            return Ok(serde_json::json!({
                "ok": false, "status": "never", "error": NOT_CONFIGURED
            }))
        }
        Err(err) => {
            return Ok(serde_json::json!({
                "ok": false, "status": "never", "error": err.code
            }))
        }
    };
    check_station_with(conn, redis, Some(&client), true).await
}

/// Version of [`check_station`] with an injected client (tests).
pub async fn check_station_with(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
    source: Option<&dyn SnapshotSource>,
    configured: bool,
) -> CoreResult<Value> {
    let Some(source) = source else {
        return Ok(serde_json::json!({
            "ok": false, "status": "never", "error": NOT_CONFIGURED
        }));
    };
    if !configured {
        return Ok(serde_json::json!({
            "ok": false, "status": "never", "error": NOT_CONFIGURED
        }));
    }
    let station_id = config::station_id();
    let outcome = poll_once(conn, source, redis, None, Some(&station_id)).await?;
    let live_state = live::get_live(conn, redis, None, Some(&station_id)).await?;
    let status = live_state
        .map(|state| state.station.status)
        .unwrap_or_else(|| "never".to_string());
    if outcome == PollOutcome::Error {
        let recorded = state::hgetall(redis, &station_id).await;
        let error = recorded
            .get("last_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| UNREACHABLE.to_string());
        return Ok(serde_json::json!({"ok": false, "status": status, "error": error}));
    }
    Ok(serde_json::json!({"ok": true, "status": status, "error": null}))
}

/// The station state key (re-exported for callers that assert on it).
pub fn state_key(station_id: &str) -> String {
    station_key(station_id)
}
