//! Pure helpers over station samples — no database, no clock.
//!
//! What "covered" means is the one rule every number here shares: a snapshot
//! stands for the time up to the next one, but never for more than `GAP_CAP_S`.
//! A station that went quiet for ten minutes therefore does not turn its last
//! reading into ten minutes of "CO2 was high" — and coverage counts only the
//! time it actually reported. The final snapshot of a series stands for one
//! snapshot interval.
//!
//! Ported from `vitals/services/environment/stats.py`.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use std::collections::BTreeMap;

/// Longest span one snapshot may stand for.
pub const GAP_CAP_S: f64 = 60.0;
/// How often the station produces a snapshot (it is fixed in the firmware).
pub const SNAPSHOT_INTERVAL_S: f64 = 10.0;

/// The `q`-th percentile (0-100) by linear interpolation, like numpy's default.
/// `None` for no values.
pub fn percentile(values: &[f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut ordered: Vec<f64> = values.to_vec();
    ordered.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if ordered.len() == 1 {
        return Some(ordered[0]);
    }
    let rank = (ordered.len() - 1) as f64 * (q / 100.0);
    let low = rank.floor() as usize;
    let high = rank.ceil() as usize;
    if low == high {
        return Some(ordered[low]);
    }
    let low_val = ordered[low];
    let high_val = ordered[high];
    Some(low_val + (high_val - low_val) * (rank - low as f64))
}

pub fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        None
    } else {
        Some(crate::util::py_sum(values.iter().copied()) / values.len() as f64)
    }
}

/// The stretch of time each snapshot stands for, in order. `timestamps` must
/// be sorted ascending.
pub fn intervals(timestamps: &[Timestamp]) -> Vec<(Timestamp, Timestamp)> {
    let mut out = Vec::with_capacity(timestamps.len());
    for (i, ts) in timestamps.iter().enumerate() {
        let span = if i + 1 < timestamps.len() {
            let diff = (timestamps[i + 1] - *ts).as_millis() as f64 / 1000.0;
            diff.min(GAP_CAP_S)
        } else {
            SNAPSHOT_INTERVAL_S
        };
        let span = span.max(0.0);
        let micros = (span * 1_000_000.0).round() as i64;
        out.push((*ts, *ts + SignedDuration::from_micros(micros)));
    }
    out
}

/// Seconds of `interval` that fall inside `[start, end)`.
pub fn clip_seconds(interval: (Timestamp, Timestamp), start: Timestamp, end: Timestamp) -> f64 {
    let low = interval.0.max(start);
    let high = interval.1.min(end);
    let secs = (high - low).as_micros() as f64 / 1_000_000.0;
    secs.max(0.0)
}

pub fn covered_seconds(timestamps: &[Timestamp], start: Timestamp, end: Timestamp) -> f64 {
    crate::util::py_sum(
        intervals(timestamps)
            .into_iter()
            .map(|iv| clip_seconds(iv, start, end)),
    )
}

/// Seconds covered in each clock hour (keys are hour starts, UTC). An interval
/// that straddles an hour boundary is split between the two.
pub fn covered_by_hour(timestamps: &[Timestamp]) -> BTreeMap<Timestamp, f64> {
    let mut out: BTreeMap<Timestamp, f64> = BTreeMap::new();
    for (lo, hi) in intervals(timestamps) {
        let dt = TimeZone::UTC.to_datetime(lo);
        let mut hour = TimeZone::UTC
            .to_timestamp(dt.date().at(dt.hour(), 0, 0, 0))
            .unwrap_or(lo);
        while hour < hi {
            let nxt = hour + SignedDuration::from_hours(1);
            let secs = clip_seconds((lo, hi), hour, nxt);
            if secs > 0.0 {
                *out.entry(hour).or_insert(0.0) += secs;
            }
            hour = nxt;
        }
    }
    out
}

/// Covered seconds, inside `[start, end)`, of the snapshots whose flag is true.
pub fn seconds_where(
    timestamps: &[Timestamp],
    flags: &[bool],
    start: Timestamp,
    end: Timestamp,
) -> f64 {
    crate::util::py_sum(
        intervals(timestamps)
            .into_iter()
            .zip(flags.iter())
            .filter(|(_, flag)| **flag)
            .map(|(iv, _)| clip_seconds(iv, start, end)),
    )
}

/// Least-squares slope of `value` against time, per hour. `None` when the
/// points are all at one instant.
pub fn slope_per_hour(points: &[(Timestamp, f64)]) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let t0 = points[0].0;
    let n = points.len() as f64;
    let xs: Vec<f64> = points
        .iter()
        .map(|(ts, _)| (*ts - t0).as_millis() as f64 / 1000.0)
        .collect();
    let ys: Vec<f64> = points.iter().map(|(_, v)| *v).collect();
    let mean_x = crate::util::py_sum(xs.iter().copied()) / n;
    let mean_y = crate::util::py_sum(ys.iter().copied()) / n;
    let var: f64 = crate::util::py_sum(xs.iter().map(|x| (x - mean_x).powi(2)));
    if var == 0.0 {
        return None;
    }
    let cov: f64 = crate::util::py_sum(
        xs.iter()
            .zip(ys.iter())
            .map(|(x, y)| (x - mean_x) * (y - mean_y)),
    );
    Some(cov / var * 3600.0)
}
