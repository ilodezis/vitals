//! Result shapes: the exact JSON the REST layer, MCP tools and exports read.

mod common;

use common::at;
use serde_json::json;
use vitals_environment::types::{
    Co2Stats, LiveNow, LiveState, LiveStation, PeriodSummary, Point, RangeStats, Window,
};

#[test]
fn a_default_live_state_keeps_nulls_in_its_dict() {
    let state = LiveState::default();
    assert_eq!(
        state.to_dict(),
        json!({
            "station": {
                "status": "never",
                "last_seen_at": null,
                "age_s": null,
                "rssi": null,
                "fw": null,
            },
            "now": {
                "co2_ppm": null,
                "temperature_c": null,
                "humidity_pct": null,
                "lux": null,
                "co2_zone": "none",
                "co2_trend_ppm_per_h": null,
            },
        })
    );
}

#[test]
fn live_values_are_iso_utc_strings() {
    let state = LiveState {
        station: LiveStation {
            status: "online".to_string(),
            last_seen_at: Some(at("2026-10-05T11:30:12")),
            age_s: Some(4),
            rssi: Some(-61),
            fw: Some("env-1.1.0".to_string()),
        },
        now: LiveNow {
            co2_ppm: Some(1520),
            temperature_c: Some(21.4),
            humidity_pct: Some(41.2),
            lux: None,
            co2_zone: "bad".to_string(),
            co2_trend_ppm_per_h: Some(240.0),
        },
    };
    assert_eq!(
        state.to_dict(),
        json!({
            "station": {
                "status": "online",
                "last_seen_at": "2026-10-05T11:30:12+00:00",
                "age_s": 4,
                "rssi": -61,
                "fw": "env-1.1.0",
            },
            "now": {
                "co2_ppm": 1520,
                "temperature_c": 21.4,
                "humidity_pct": 41.2,
                "lux": null,
                "co2_zone": "bad",
                "co2_trend_ppm_per_h": 240.0,
            },
        })
    );
}

#[test]
fn a_point_carries_its_utc_ts_and_extremes() {
    let point = Point {
        ts: at("2026-10-05T09:00:00"),
        co2_ppm: Some(612.4),
        temperature_c: Some(21.37),
        humidity_pct: Some(44.04),
        lux: None,
        co2_max: Some(652.0),
        co2_min: Some(582.0),
    };
    assert_eq!(
        point.to_dict(),
        json!({
            "ts": "2026-10-05T09:00:00+00:00",
            "co2_ppm": 612.4,
            "temperature_c": 21.37,
            "humidity_pct": 44.04,
            "lux": null,
            "co2_max": 652.0,
            "co2_min": 582.0,
        })
    );
}

#[test]
fn a_period_summary_is_date_window_and_numbers() {
    let summary = PeriodSummary {
        date: common::date(2026, 9, 30),
        window: Window {
            start: at("2026-09-29T21:00:00"),
            end: at("2026-09-30T09:00:00"),
            basis: Some("sleep".to_string()),
        },
        samples: 2000,
        coverage_pct: 93.4,
        co2: Co2Stats {
            median: Some(812.0),
            p90: Some(1180.0),
            max: Some(1620.0),
            minutes_above_warn: 95.0,
            minutes_above_bad: 22.5,
        },
        temperature: RangeStats {
            min: Some(19.2),
            mean: Some(20.1),
            max: Some(21.0),
        },
        humidity: RangeStats::default(),
    };
    assert_eq!(
        summary.to_dict(),
        json!({
            "date": "2026-09-30",
            "window": {
                "start": "2026-09-29T21:00:00+00:00",
                "end": "2026-09-30T09:00:00+00:00",
                "basis": "sleep",
            },
            "samples": 2000,
            "coverage_pct": 93.4,
            "co2": {
                "median": 812.0,
                "p90": 1180.0,
                "max": 1620.0,
                "minutes_above_warn": 95.0,
                "minutes_above_bad": 22.5,
            },
            "temperature": {"min": 19.2, "mean": 20.1, "max": 21.0},
            "humidity": {"min": null, "mean": null, "max": null},
        })
    );
}
