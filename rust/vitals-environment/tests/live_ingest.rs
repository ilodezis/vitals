//! The live state, the station snapshot ingest, and the poll job.

mod common;

use async_trait::async_trait;
use common::{add_sample_row, add_samples, at, migrated_db, spec};
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Map, Value};
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::timeutils::as_utc;
use vitals_environment::ingest::{self, PollOutcome, SnapshotSource};
use vitals_environment::live::{self, co2_zone, get_live, station_status};
use vitals_environment::settings::sanitize;
use vitals_environment::types::{
    LiveState, STATUS_NEVER, STATUS_OFFLINE, STATUS_ONLINE, STATUS_STALE,
};
use vitals_integrations::esphome::{
    StationError, StationSnapshot, BAD_STATUS, NOT_CONFIGURED, UNAUTHORIZED,
};
use vitals_runtime::RedisHandle;

fn now() -> Timestamp {
    at("2026-10-05T12:00:00")
}
fn now_at() -> Timestamp {
    at("2026-10-05T12:00:30")
}
fn t_station() -> i64 {
    at("2026-10-05T12:00:25").as_second()
}

// ── live ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_station_that_never_reported_has_no_live_state() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    assert!(
        get_live(&mut conn, Some(&redis), Some(now()), Some("bedroom"))
            .await
            .expect("live")
            .is_none()
    );
    assert!(get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .is_none());
}

#[test]
fn zones_at_the_default_thresholds() {
    let cfg = sanitize(&Value::Null);
    for (co2, zone) in [
        (None, "none"),
        (Some(0.0), "good"),
        (Some(799.0), "good"),
        (Some(800.0), "ok"),
        (Some(999.0), "ok"),
        (Some(1000.0), "warn"),
        (Some(1399.0), "warn"),
        (Some(1400.0), "bad"),
        (Some(5000.0), "bad"),
    ] {
        assert_eq!(co2_zone(co2, &cfg), zone, "co2 {co2:?}");
    }
}

#[test]
fn zones_follow_the_owners_thresholds() {
    let cfg = sanitize(&json!({"co2_ok_max": 600, "co2_warn": 700, "co2_bad": 900}));
    let zones: Vec<String> = [599.0, 600.0, 699.0, 700.0, 899.0, 900.0]
        .into_iter()
        .map(|v| co2_zone(Some(v), &cfg))
        .collect();
    assert_eq!(zones, vec!["good", "ok", "ok", "warn", "warn", "bad"]);
}

#[test]
fn station_status_from_the_age_of_the_last_snapshot() {
    let cases = [
        (0.0, 10, "online"),
        (30.0, 10, "online"),
        (31.0, 10, "stale"),
        (300.0, 10, "stale"),
        (301.0, 10, "offline"),
        (3600.0, 10, "offline"),
        (30.0, 5, "online"),
        (31.0, 5, "stale"),
        (180.0, 60, "online"),
        (181.0, 60, "stale"),
    ];
    for (age, poll, status) in cases {
        assert_eq!(station_status(age, poll), status, "age {age} poll {poll}");
    }
    assert_eq!(STATUS_NEVER, "never");
    assert_eq!(STATUS_ONLINE, "online");
    assert_eq!(STATUS_STALE, "stale");
    assert_eq!(STATUS_OFFLINE, "offline");
}

#[tokio::test]
async fn the_latest_reading_comes_from_the_database() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_secs(40), 3)
            .co2_fn(|i| Some(700 + i as i64 * 10))
            .temp(21.5)
            .rh(44.0),
    )
    .await
    .expect("samples");
    let state: LiveState = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(state.now.co2_ppm, Some(720));
    assert_eq!(state.now.temperature_c, Some(21.5));
    assert_eq!(state.now.humidity_pct, Some(44.0));
    assert_eq!(state.now.co2_zone, "good");
    assert_eq!(state.station.status, "online");
    assert_eq!(state.station.age_s, Some(20));
    assert_eq!(
        state.station.last_seen_at,
        Some(now() - SignedDuration::from_secs(20))
    );
}

#[tokio::test]
async fn the_rssi_and_firmware_come_from_the_sample() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_sample_row(
        &mut conn,
        now() - SignedDuration::from_secs(5),
        1,
        "bedroom",
        "b1",
        Some(800),
        Some(21.0),
        Some(45.0),
        Some(json!({"rssi": -61, "fw": "env-1.1.0"})),
    )
    .await
    .expect("sample");
    let state = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(state.station.rssi, Some(-61));
    assert_eq!(state.station.fw.as_deref(), Some("env-1.1.0"));
}

#[tokio::test]
async fn the_cache_is_preferred_and_the_database_is_the_fallback() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_secs(30), 1).co2(500),
    )
    .await
    .expect("sample");
    let redis = RedisHandle::memory();
    let received = now() - SignedDuration::from_secs(4);
    redis
        .set(
            &live::live_key("bedroom"),
            &json!({
                "ts": received.to_string(),
                "received_at": received.to_string(),
                "boot": "b1", "seq": 9, "co2_ppm": 1450, "temperature_c": 23.0,
                "humidity_pct": 38.0, "lux": null, "rssi": -70, "fw": "x",
            })
            .to_string(),
        )
        .await;
    let cached = get_live(&mut conn, Some(&redis), Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(cached.now.co2_ppm, Some(1450));
    assert_eq!(cached.now.co2_zone, "bad");
    assert_eq!(cached.station.age_s, Some(4));

    redis.del(&live::live_key("bedroom")).await;
    let from_db = get_live(&mut conn, Some(&redis), Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(from_db.now.co2_ppm, Some(500));
}

#[tokio::test]
async fn an_unreadable_cache_falls_back_to_the_database() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_secs(10), 1).co2(640),
    )
    .await
    .expect("sample");
    let redis = RedisHandle::memory();
    redis.set(&live::live_key("bedroom"), "{not json").await;
    let state = get_live(&mut conn, Some(&redis), Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(state.now.co2_ppm, Some(640));
}

#[tokio::test]
async fn a_quiet_station_ages_into_stale_and_offline() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(now() - SignedDuration::from_mins(2), 1))
        .await
        .expect("sample");
    assert_eq!(
        get_live(&mut conn, None, Some(now()), Some("bedroom"))
            .await
            .expect("live")
            .expect("state")
            .station
            .status,
        "stale"
    );
    assert_eq!(
        get_live(
            &mut conn,
            None,
            Some(now() + SignedDuration::from_mins(10)),
            Some("bedroom")
        )
        .await
        .expect("live")
        .expect("state")
        .station
        .status,
        "offline"
    );
}

#[tokio::test]
async fn the_zone_uses_the_saved_thresholds() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_secs(10), 1).co2(850),
    )
    .await
    .expect("sample");
    assert_eq!(
        get_live(&mut conn, None, Some(now()), Some("bedroom"))
            .await
            .expect("live")
            .expect("state")
            .now
            .co2_zone,
        "ok"
    );
    vitals_environment::settings::set_settings(
        &mut conn,
        &json!({"co2_ok_max": 700, "co2_warn": 800, "co2_bad": 900}),
    )
    .await
    .expect("settings");
    assert_eq!(
        get_live(&mut conn, None, Some(now()), Some("bedroom"))
            .await
            .expect("live")
            .expect("state")
            .now
            .co2_zone,
        "warn"
    );
}

#[tokio::test]
async fn a_steady_rise_reads_as_its_rate_per_hour() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(15), 90).co2_fn(|i| Some(600 + i as i64)),
    )
    .await
    .expect("samples");
    let state = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    common::assert_close(state.now.co2_trend_ppm_per_h.unwrap(), 360.0, 0.1);
}

#[tokio::test]
async fn a_fall_is_negative_and_flat_is_zero() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(15), 90).co2_fn(|i| Some(1200 - 2 * i as i64)),
    )
    .await
    .expect("fall");
    let state = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    common::assert_close(state.now.co2_trend_ppm_per_h.unwrap(), -720.0, 0.1);

    let db2 = migrated_db().await;
    let mut conn2 = db2.acquire().await.expect("conn2");
    add_samples(
        &mut conn2,
        spec(now() - SignedDuration::from_mins(10), 60).co2(700),
    )
    .await
    .expect("flat");
    let flat = get_live(&mut conn2, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(flat.now.co2_trend_ppm_per_h, Some(0.0));
}

#[tokio::test]
async fn the_trend_needs_six_readings() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_secs(50), 5).co2_fn(|i| Some(600 + i as i64)),
    )
    .await
    .expect("five");
    assert_eq!(
        get_live(&mut conn, None, Some(now()), Some("bedroom"))
            .await
            .expect("live")
            .expect("state")
            .now
            .co2_trend_ppm_per_h,
        None
    );
    add_samples(&mut conn, spec(now(), 1).co2(700).first_seq(100))
        .await
        .expect("sixth");
    assert!(get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state")
        .now
        .co2_trend_ppm_per_h
        .is_some());
}

#[tokio::test]
async fn the_trend_only_looks_at_the_last_fifteen_minutes() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(80), 60).co2_fn(|i| Some(400 + 10 * i as i64)),
    )
    .await
    .expect("old");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(10), 60)
            .co2(900)
            .first_seq(1000),
    )
    .await
    .expect("recent");
    let state = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(state.now.co2_trend_ppm_per_h, Some(0.0));
}

#[tokio::test]
async fn no_trend_from_a_stale_series() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(14), 60).co2_fn(|i| Some(600 + i as i64)),
    )
    .await
    .expect("samples");
    let state = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    assert_eq!(state.now.co2_trend_ppm_per_h, None);
}

#[tokio::test]
async fn missing_co2_readings_are_skipped_in_the_trend() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(10), 60).co2_fn(|i| {
            if i % 2 == 0 {
                Some(600 + i as i64)
            } else {
                None
            }
        }),
    )
    .await
    .expect("samples");
    let state = get_live(&mut conn, None, Some(now()), Some("bedroom"))
        .await
        .expect("live")
        .expect("state");
    common::assert_close(state.now.co2_trend_ppm_per_h.unwrap(), 360.0, 0.5);
}

// ── Turning a snapshot into a row ─────────────────────────────────────────────

fn snapshot(seq: i64) -> StationSnapshot {
    let mut extra = Map::new();
    extra.insert("up".into(), json!(547020));
    extra.insert("rssi".into(), json!(-61));
    extra.insert("heap".into(), json!(142336));
    extra.insert("fw".into(), json!("env-1.1.0"));
    StationSnapshot {
        boot: "9f3a1c2e".to_string(),
        seq,
        t: Some(t_station()),
        co2: Some(812),
        temp: Some(21.4),
        rh: Some(41.2),
        lux: None,
        extra,
    }
}

#[test]
fn a_clean_snapshot_becomes_a_clean_row() {
    let mut snap = snapshot(1);
    snap.extra.insert("lux_max".into(), json!(4.0));
    let row = ingest::build_row(&snap, "bedroom", now_at(), false);
    assert_eq!(row.ts, at("2026-10-05T12:00:25"));
    assert_eq!(row.received_at, now_at());
    assert_eq!(row.time_basis, "device");
    assert_eq!(row.quality, 0);
    assert_eq!(
        (row.co2_ppm, row.temperature_c, row.humidity_pct),
        (Some(812), Some(21.4), Some(41.2))
    );
    assert_eq!(row.lux_max, Some(4.0));
    let extra = row.extra.clone().expect("extra");
    assert!(extra.get("lux_max").is_none());
    assert_eq!(extra["rssi"], json!(-61));
    assert_eq!(extra["fw"], json!("env-1.1.0"));
    assert_eq!(row.date, common::date(2026, 10, 5));
    let json_row = row.to_json();
    assert_eq!(json_row["domain"], json!("environment"));
    assert_eq!(json_row["source"], json!("esphome"));
}

#[test]
fn the_local_date_follows_the_zone_not_utc() {
    let late = at("2026-10-05T22:30:00"); // 01:30 the next day, local
    let mut snap = snapshot(1);
    snap.t = Some(late.as_second());
    let row = ingest::build_row(&snap, "bedroom", late, false);
    assert_eq!(row.date, common::date(2026, 10, 6));
}

#[test]
fn a_station_without_real_time_is_filed_under_the_receipt_time() {
    for t in [
        None,
        Some(0),
        Some(86400),
        Some(at("2025-12-31T00:00:00").as_second()),
    ] {
        let mut snap = snapshot(1);
        snap.t = t;
        let row = ingest::build_row(&snap, "bedroom", now_at(), false);
        assert_eq!(row.ts, now_at(), "t={t:?}");
        assert_eq!(row.time_basis, "received");
        assert_ne!(row.quality & ingest::Q_CLOCK_UNSYNCED, 0);
    }
}

#[test]
fn a_clock_far_from_ours_is_not_trusted_but_not_lost() {
    let far = at("2026-10-05T09:00:00").as_second();
    let mut snap = snapshot(1);
    snap.t = Some(far);
    let row = ingest::build_row(&snap, "bedroom", now_at(), false);
    assert_eq!(row.ts, now_at());
    assert_eq!(row.time_basis, "received");
    assert_eq!(row.extra.expect("extra")["t"], json!(far));
}

#[test]
fn impossible_values_are_nulled_and_kept() {
    let mut snap = snapshot(1);
    snap.co2 = Some(20000);
    snap.temp = Some(99.0);
    snap.rh = Some(130.0);
    let row = ingest::build_row(&snap, "bedroom", now_at(), false);
    assert_eq!(
        (row.co2_ppm, row.temperature_c, row.humidity_pct),
        (None, None, None)
    );
    assert_ne!(row.quality & ingest::Q_OUT_OF_RANGE, 0);
    assert_eq!(
        row.extra.expect("extra")["out_of_range"],
        json!({"co2": 20000, "temp": 99.0, "rh": 130.0})
    );
}

#[test]
fn range_edges_are_valid() {
    let mut snap = snapshot(1);
    snap.co2 = Some(0);
    snap.temp = Some(-20.0);
    snap.rh = Some(100.0);
    let row = ingest::build_row(&snap, "bedroom", now_at(), false);
    assert_eq!(
        (row.co2_ppm, row.temperature_c, row.humidity_pct),
        (Some(0), Some(-20.0), Some(100.0))
    );
    assert_eq!(row.quality & ingest::Q_OUT_OF_RANGE, 0);
}

#[test]
fn a_missing_sensor_is_flagged_and_stays_null() {
    let mut snap = snapshot(1);
    snap.co2 = None;
    let row = ingest::build_row(&snap, "bedroom", now_at(), false);
    assert_eq!(row.co2_ppm, None);
    assert_eq!(row.temperature_c, Some(21.4));
    assert_ne!(row.quality & ingest::Q_MISSING, 0);
    assert_eq!(row.quality & ingest::Q_OUT_OF_RANGE, 0);
}

// ── poll_once ─────────────────────────────────────────────────────────────────

struct MockStation {
    current: StationSnapshot,
    error: Option<StationError>,
    requests: std::sync::atomic::AtomicUsize,
}

impl MockStation {
    fn new(snap: StationSnapshot) -> Self {
        Self {
            current: snap,
            error: None,
            requests: std::sync::atomic::AtomicUsize::new(0),
        }
    }
    fn failing(code: &str) -> Self {
        let mut station = Self::new(snapshot(1));
        station.error = Some(StationError::new(code, "failed"));
        station
    }
    fn requests(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl SnapshotSource for MockStation {
    async fn snapshot(&self) -> Result<StationSnapshot, StationError> {
        self.requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match &self.error {
            Some(err) => Err(err.clone()),
            None => Ok(self.current.clone()),
        }
    }
}

async fn rows(conn: &mut Conn) -> Vec<vitals_core::db::DbRow> {
    conn.query_all("SELECT * FROM environment_samples ORDER BY id", vec![])
        .await
        .expect("rows")
}

async fn state_fields(redis: &RedisHandle) -> Map<String, Value> {
    vitals_environment::state::hgetall(Some(redis), "bedroom").await
}

fn field(state: &Map<String, Value>, key: &str) -> String {
    state
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn a_poll_stores_one_row() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let station = MockStation::new(snapshot(10));
    let outcome = ingest::poll_once(&mut conn, &station, None, Some(now_at()), Some("bedroom"))
        .await
        .expect("poll");
    assert_eq!(outcome, PollOutcome::Inserted);
    let rows = rows(&mut conn).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (
            row.str("station_id").as_deref(),
            row.str("boot_id").as_deref(),
            row.opt_int("seq")
        ),
        (Some("bedroom"), Some("9f3a1c2e"), Some(10))
    );
    assert_eq!(
        row.datetime("ts").map(as_utc),
        Some(at("2026-10-05T12:00:25"))
    );
    assert_eq!(row.opt_int("co2_ppm"), Some(812));
    assert_eq!(row.str("domain").as_deref(), Some("environment"));
    assert_eq!(row.str("source").as_deref(), Some("esphome"));
}

#[tokio::test]
async fn asking_twice_for_the_same_snapshot_changes_nothing() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let station = MockStation::new(snapshot(10));
    assert_eq!(
        ingest::poll_once(&mut conn, &station, None, Some(now_at()), Some("bedroom"))
            .await
            .expect("first"),
        PollOutcome::Inserted
    );
    assert_eq!(
        ingest::poll_once(
            &mut conn,
            &station,
            None,
            Some(now_at() + SignedDuration::from_secs(10)),
            Some("bedroom")
        )
        .await
        .expect("second"),
        PollOutcome::Duplicate
    );
    assert_eq!(rows(&mut conn).await.len(), 1);
}

#[tokio::test]
async fn a_new_seq_is_a_new_row_and_a_reboot_never_collides() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let mut station = MockStation::new(snapshot(1));
    for (boot, seq) in [("aaaa", 1), ("aaaa", 2), ("bbbb", 1), ("bbbb", 2)] {
        station.current = snapshot(seq);
        station.current.boot = boot.to_string();
        assert_eq!(
            ingest::poll_once(&mut conn, &station, None, Some(now_at()), Some("bedroom"))
                .await
                .expect("poll"),
            PollOutcome::Inserted
        );
    }
    assert_eq!(rows(&mut conn).await.len(), 4);
    station.current = snapshot(1);
    station.current.boot = "aaaa".to_string();
    assert_eq!(
        ingest::poll_once(&mut conn, &station, None, Some(now_at()), Some("bedroom"))
            .await
            .expect("dup"),
        PollOutcome::Duplicate
    );
}

#[tokio::test]
async fn a_failed_poll_writes_nothing_and_reports_the_error() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let station = MockStation::failing(BAD_STATUS);
    let outcome = ingest::poll_once(
        &mut conn,
        &station,
        Some(&redis),
        Some(now_at()),
        Some("bedroom"),
    )
    .await
    .expect("poll");
    assert_eq!(outcome, PollOutcome::Error);
    assert!(rows(&mut conn).await.is_empty());
    let state = state_fields(&redis).await;
    assert_eq!(field(&state, "last_error"), BAD_STATUS);
    assert_eq!(field(&state, "fail_count"), "1");
}

#[tokio::test]
async fn failures_back_off_up_to_five_minutes_and_a_success_resets() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let mut station = MockStation::failing(BAD_STATUS);
    let mut pauses = Vec::new();
    for _ in 0..8 {
        ingest::poll_once(
            &mut conn,
            &station,
            Some(&redis),
            Some(now_at()),
            Some("bedroom"),
        )
        .await
        .expect("poll");
        let state = state_fields(&redis).await;
        let retry: f64 = field(&state, "retry_at").parse().unwrap_or(0.0);
        pauses.push((retry - now_at().as_second() as f64).round() as i64);
    }
    assert_eq!(&pauses[..4], &[10, 20, 40, 80]);
    assert_eq!(*pauses.iter().max().unwrap(), ingest::MAX_BACKOFF_S);
    let mut sorted = pauses.clone();
    sorted.sort();
    assert_eq!(pauses, sorted);

    station.error = None;
    station.current = snapshot(1);
    assert_eq!(
        ingest::poll_once(
            &mut conn,
            &station,
            Some(&redis),
            Some(now_at()),
            Some("bedroom")
        )
        .await
        .expect("poll"),
        PollOutcome::Inserted
    );
    let state = state_fields(&redis).await;
    assert_eq!(field(&state, "fail_count"), "0");
    assert_eq!(field(&state, "retry_at"), "");
    assert_eq!(field(&state, "last_error"), "");
    assert_eq!(field(&state, "boot"), "9f3a1c2e");
    assert_eq!(field(&state, "seq_head"), "1");
    assert!(!field(&state, "last_ok_at").is_empty());
}

#[tokio::test]
async fn a_poll_publishes_the_live_reading() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let mut snap = snapshot(3);
    snap.co2 = Some(905);
    let station = MockStation::new(snap);
    ingest::poll_once(
        &mut conn,
        &station,
        Some(&redis),
        Some(now_at()),
        Some("bedroom"),
    )
    .await
    .expect("poll");
    let cached: Value =
        serde_json::from_str(&redis.get(&live::live_key("bedroom")).await.expect("cached"))
            .expect("json");
    assert_eq!(cached["co2_ppm"], json!(905));
    assert_eq!(cached["seq"], json!(3));
    assert_eq!(cached["rssi"], json!(-61));
    let ttl = redis.ttl(&live::live_key("bedroom")).await.unwrap_or(-1);
    assert!(ttl > 0 && ttl <= live::LIVE_TTL_S as i64);
}

#[tokio::test]
async fn an_older_snapshot_does_not_roll_the_live_reading_back() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let mut station = MockStation::new(snapshot(20));
    station.current.co2 = Some(1000);
    ingest::poll_once(
        &mut conn,
        &station,
        Some(&redis),
        Some(now_at()),
        Some("bedroom"),
    )
    .await
    .expect("poll");

    station.current = snapshot(2);
    station.current.boot = "old".to_string();
    station.current.t = Some(t_station() - 300);
    station.current.co2 = Some(500);
    ingest::poll_once(
        &mut conn,
        &station,
        Some(&redis),
        Some(now_at()),
        Some("bedroom"),
    )
    .await
    .expect("poll old");

    assert_eq!(rows(&mut conn).await.len(), 2);
    let cached: Value =
        serde_json::from_str(&redis.get(&live::live_key("bedroom")).await.expect("cached"))
            .expect("json");
    assert_eq!(cached["co2_ppm"], json!(1000));
}

#[tokio::test]
async fn a_frozen_sensor_is_flagged_after_half_an_hour() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let mut station = MockStation::new(snapshot(1));
    let start = at("2026-10-05T12:00:00");
    for i in (0..32 * 60).step_by(60) {
        let moment = start + SignedDuration::from_secs(i);
        let mut snap = snapshot(i / 60 + 1);
        snap.t = Some(moment.as_second());
        snap.co2 = Some(700);
        snap.temp = Some(22.0);
        snap.rh = Some(40.0);
        station.current = snap;
        ingest::poll_once(
            &mut conn,
            &station,
            Some(&redis),
            Some(moment),
            Some("bedroom"),
        )
        .await
        .expect("poll");
    }
    let rows = rows(&mut conn).await;
    let flagged: Vec<i64> = rows
        .iter()
        .filter(|r| r.opt_int("quality").unwrap_or(0) & ingest::Q_STALE != 0)
        .filter_map(|r| r.opt_int("seq"))
        .collect();
    assert!(!flagged.is_empty());
    assert_eq!(*flagged.iter().min().unwrap(), 31);
    assert!(rows[..30]
        .iter()
        .all(|r| r.opt_int("quality").unwrap_or(0) & ingest::Q_STALE == 0));
}

#[tokio::test]
async fn a_moving_sensor_is_never_flagged() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let mut station = MockStation::new(snapshot(1));
    let start = at("2026-10-05T12:00:00");
    for i in 0..40 {
        let moment = start + SignedDuration::from_mins(i);
        let mut snap = snapshot(i + 1);
        snap.t = Some(moment.as_second());
        snap.co2 = Some(700 + i);
        station.current = snap;
        ingest::poll_once(
            &mut conn,
            &station,
            Some(&redis),
            Some(moment),
            Some("bedroom"),
        )
        .await
        .expect("poll");
    }
    assert!(rows(&mut conn)
        .await
        .iter()
        .all(|r| r.opt_int("quality").unwrap_or(0) & ingest::Q_STALE == 0));
}

// ── The scheduled job ─────────────────────────────────────────────────────────

async fn enable_environment(conn: &mut Conn) {
    vitals_settings::modules_service::set_module_enabled(conn, None, "environment", true)
        .await
        .expect("enable");
}

#[tokio::test]
async fn the_job_polls_and_commits() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    let station = MockStation::new(snapshot(1));
    let outcome = ingest::poll_job_with(
        &mut conn,
        None,
        "http://station.test",
        "bedroom",
        &station,
        Some(now_at()),
    )
    .await
    .expect("job");
    assert_eq!(outcome, Some(PollOutcome::Inserted));
    assert_eq!(station.requests(), 1);
    assert_eq!(rows(&mut conn).await.len(), 1);
}

#[tokio::test]
async fn the_job_makes_no_request_without_a_station() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    let station = MockStation::new(snapshot(1));
    let outcome = ingest::poll_job_with(&mut conn, None, "", "bedroom", &station, Some(now_at()))
        .await
        .expect("job");
    assert_eq!(outcome, None);
    assert_eq!(station.requests(), 0);
    assert!(rows(&mut conn).await.is_empty());
}

#[tokio::test]
async fn the_job_makes_no_request_while_the_module_is_off() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "environment", false)
        .await
        .expect("disable");
    let station = MockStation::new(snapshot(1));
    let outcome = ingest::poll_job_with(
        &mut conn,
        None,
        "http://station.test",
        "bedroom",
        &station,
        Some(now_at()),
    )
    .await
    .expect("job");
    assert_eq!(outcome, None);
    assert_eq!(station.requests(), 0);
    assert!(rows(&mut conn).await.is_empty());
}

#[tokio::test]
async fn the_job_sits_out_a_backoff_pause() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    let redis = RedisHandle::memory();
    let station = MockStation::failing(BAD_STATUS);
    let first = ingest::poll_job_with(
        &mut conn,
        Some(&redis),
        "http://station.test",
        "bedroom",
        &station,
        Some(now_at()),
    )
    .await
    .expect("first");
    assert_eq!(first, Some(PollOutcome::Error));
    let second = ingest::poll_job_with(
        &mut conn,
        Some(&redis),
        "http://station.test",
        "bedroom",
        &station,
        Some(now_at()),
    )
    .await
    .expect("second");
    assert_eq!(second, None);
    assert_eq!(station.requests(), 1);
}

// ── The "check the connection" button ─────────────────────────────────────────

#[tokio::test]
async fn check_reports_success_even_inside_a_pause() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let mut station = MockStation::failing(BAD_STATUS);
    let first = ingest::check_station_with(&mut conn, Some(&redis), Some(&station), true)
        .await
        .expect("check");
    assert_eq!(
        first,
        json!({"ok": false, "status": "never", "error": BAD_STATUS})
    );

    station.error = None;
    station.current = snapshot(2);
    station.current.t = Some(Timestamp::now().as_second());
    let second = ingest::check_station_with(&mut conn, Some(&redis), Some(&station), true)
        .await
        .expect("check");
    assert_eq!(
        second,
        json!({"ok": true, "status": "online", "error": null})
    );
}

#[tokio::test]
async fn check_without_a_station_says_so() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    let result = ingest::check_station_with(&mut conn, Some(&redis), None, false)
        .await
        .expect("check");
    assert_eq!(
        result,
        json!({"ok": false, "status": "never", "error": NOT_CONFIGURED})
    );
    let _ = UNAUTHORIZED;
}

#[tokio::test]
async fn the_unique_snapshot_key_holds_in_the_database() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(now(), 1)).await.expect("first");
    let second = add_samples(&mut conn, spec(now(), 1)).await;
    assert!(
        second.is_err(),
        "duplicate snapshot must violate the unique key"
    );
}

// Keep unused placeholder out of the public surface.
#[allow(dead_code)]
const _UNUSED: Option<vitals_environment::types::LiveState> = None;
