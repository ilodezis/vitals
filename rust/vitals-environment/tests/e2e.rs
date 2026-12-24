//! The whole path on simulated hardware: the station source → the real poller →
//! `environment_samples` → the rollup → the real reads.

mod common;

use async_trait::async_trait;
use common::{date, migrated_db};
use jiff::{SignedDuration, Timestamp};
use serde_json::Map;
use std::sync::Mutex;
use vitals_core::timeutils::local_naive_to_utc;
use vitals_environment::context;
use vitals_environment::ingest::{self, SnapshotSource};
use vitals_environment::rollup;
use vitals_integrations::esphome::{StationError, StationSnapshot};

fn night_start_epoch() -> Timestamp {
    // 00:00 local on 2026-09-30.
    local_naive_to_utc(date(2026, 9, 30).at(0, 0, 0, 0))
}

struct Simulator {
    boot: String,
    seq: i64,
    co2: f64,
    clock: i64,
    down: bool,
    reboots_after: Option<i64>,
}

impl Simulator {
    fn rising(start: i64) -> Self {
        Self {
            boot: "sim-a".to_string(),
            seq: 0,
            co2: 500.0,
            clock: start,
            down: false,
            reboots_after: None,
        }
    }
    fn with_reboot(mut self, after: i64) -> Self {
        self.reboots_after = Some(after);
        self
    }
    /// Next snapshot for a 10 s station tick.
    fn advance(&mut self) -> Option<StationSnapshot> {
        if self.down {
            return None;
        }
        self.clock += 10;
        self.seq += 1;
        if let Some(after) = self.reboots_after {
            if self.seq > after {
                self.boot = "sim-b".to_string();
                self.seq = 1;
                self.reboots_after = None;
            }
        }
        self.co2 = (self.co2 + 3.0).min(1690.0);
        let mut extra = Map::new();
        extra.insert("rssi".into(), serde_json::json!(-61));
        extra.insert("fw".into(), serde_json::json!("env-1.1.0"));
        Some(StationSnapshot {
            boot: self.boot.clone(),
            seq: self.seq,
            t: Some(self.clock),
            co2: Some(self.co2.round() as i64),
            temp: Some(21.0),
            rh: Some(45.0),
            lux: None,
            extra,
        })
    }
}

struct SimSource(Mutex<Simulator>);

#[async_trait]
impl SnapshotSource for SimSource {
    async fn snapshot(&self) -> Result<StationSnapshot, StationError> {
        let mut guard = self
            .0
            .lock()
            .map_err(|e| StationError::new("bad_response", e.to_string()))?;
        guard
            .advance()
            .ok_or_else(|| StationError::new("unreachable", "simulated outage"))
    }
}

async fn poll_many(
    conn: &mut vitals_core::db::Conn,
    source: &SimSource,
    count: usize,
    step_s: i64,
) {
    let start = night_start_epoch();
    for i in 0..count {
        let now = start + SignedDuration::from_secs(i as i64 * step_s);
        ingest::poll_once(conn, source, None, Some(now), Some("bedroom"))
            .await
            .expect("poll");
    }
}

#[tokio::test]
async fn a_simulated_co2_climb_shows_up_as_a_night_summary() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let source = SimSource(Mutex::new(Simulator::rising(
        night_start_epoch().as_second(),
    )));
    poll_many(&mut conn, &source, 360, 10).await;

    let night = context::night_view(&mut conn, date(2026, 9, 30))
        .await
        .expect("night");
    assert_eq!(night["samples"], serde_json::json!(360));
    let co2_max = night["co2"]["max"].as_i64().unwrap_or_default();
    assert!((1500..=1700).contains(&co2_max), "{co2_max}");
    assert!(night["co2"]["minutes_above_bad"].as_f64().unwrap_or(0.0) > 0.5);
    assert!(
        night["co2"]["minutes_above_warn"].as_f64().unwrap_or(0.0)
            >= night["co2"]["minutes_above_bad"].as_f64().unwrap_or(0.0)
    );
    // one hour of a twelve-hour window: the rest is a gap, and the summary says so
    let coverage = night["coverage_pct"].as_f64().unwrap_or_default();
    assert!((7.5..=9.0).contains(&coverage), "{coverage}");
    assert_eq!(
        night["window"],
        serde_json::json!({"start": "2026-09-30T00:00", "end": "2026-09-30T12:00", "basis": "clock"})
    );
}

#[tokio::test]
async fn the_rolled_up_hours_follow_the_scenario() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let source = SimSource(Mutex::new(Simulator::rising(
        night_start_epoch().as_second(),
    )));
    poll_many(&mut conn, &source, 360, 10).await;
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        night_start_epoch(),
        night_start_epoch() + SignedDuration::from_hours(2),
    )
    .await
    .expect("rollup");

    let out = context::history_view(
        &mut conn,
        Some(date(2026, 9, 30)),
        Some(date(2026, 9, 30)),
        "hour",
        800,
    )
    .await
    .expect("history");
    assert_eq!(
        out["columns"].as_array().expect("columns")[..2].to_vec(),
        vec![serde_json::json!("ts"), serde_json::json!("co2_ppm")]
    );
    let first: Map<String, serde_json::Value> = {
        let columns = out["columns"].as_array().expect("columns");
        columns
            .iter()
            .zip(out["rows"][0].as_array().expect("row").iter())
            .map(|(c, v)| (c.as_str().unwrap_or_default().to_string(), v.clone()))
            .collect()
    };
    assert_eq!(first["ts"], serde_json::json!("2026-09-30T00:00"));
    let co2_max = first["co2_max"].as_i64().unwrap_or_default();
    let co2_min = first["co2_min"].as_i64().unwrap_or_default();
    assert!(co2_max >= 1500 && co2_min < 800);
    assert!(first["co2_ppm"].as_f64().unwrap_or(0.0) > co2_min as f64);
}

#[tokio::test]
async fn a_reboot_keeps_every_snapshot_because_boot_and_seq_travel_together() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let source = SimSource(Mutex::new(
        Simulator::rising(night_start_epoch().as_second()).with_reboot(30),
    ));
    poll_many(&mut conn, &source, 60, 10).await;
    let boots = conn
        .query_all(
            "SELECT DISTINCT boot_id FROM environment_samples ORDER BY boot_id",
            vec![],
        )
        .await
        .expect("boots");
    assert_eq!(boots.len(), 2);
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_samples", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(60));
}

struct FixedSource(StationSnapshot);

#[async_trait]
impl SnapshotSource for FixedSource {
    async fn snapshot(&self) -> Result<StationSnapshot, StationError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn polling_the_same_snapshot_twice_stores_it_once() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let mut extra = Map::new();
    extra.insert("rssi".into(), serde_json::json!(-61));
    let fixed = FixedSource(StationSnapshot {
        boot: "sim-a".to_string(),
        seq: 1,
        t: Some(night_start_epoch().as_second()),
        co2: Some(700),
        temp: Some(21.0),
        rh: Some(45.0),
        lux: None,
        extra,
    });
    let mut outcomes = Vec::new();
    for i in 0..5 {
        let now = night_start_epoch() + SignedDuration::from_secs(i * 10);
        let outcome = ingest::poll_once(&mut conn, &fixed, None, Some(now), Some("bedroom"))
            .await
            .expect("poll");
        outcomes.push(outcome.as_str());
    }
    assert_eq!(outcomes.first(), Some(&"inserted"));
    assert_eq!(
        outcomes.iter().filter(|o| **o == "inserted").count(),
        1,
        "{outcomes:?}"
    );
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_samples", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(1));
}

#[tokio::test]
async fn a_dropped_connection_is_an_error_outcome_not_a_crash() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let mut sim = Simulator::rising(night_start_epoch().as_second());
    sim.down = true;
    let source = SimSource(Mutex::new(sim));
    let mut outcomes = Vec::new();
    for i in 0..2 {
        let now = night_start_epoch() + SignedDuration::from_secs(i * 10);
        outcomes.push(
            ingest::poll_once(&mut conn, &source, None, Some(now), Some("bedroom"))
                .await
                .expect("poll")
                .as_str(),
        );
    }
    assert_eq!(outcomes, vec!["error", "error"]);
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_samples", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(0));
}
