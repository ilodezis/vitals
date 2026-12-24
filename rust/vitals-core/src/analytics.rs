//! Pure analytical functions (no DB, no I/O), ported from
//! `vitals/services/analytics/{__init__,rolling,regression,navy}.py`.

use crate::errors::{CoreError, CoreResult};
use jiff::civil::Date;
use jiff::ToSpan;

pub type Point = (Date, f64);
pub type DateRange = (Date, Option<Date>);

// Slopes below this (value-units per day) are treated as flat.
const FLAT_SLOPE_EPS: f64 = 1e-9;

/// Round to a fixed number of decimals using round-half-even.
pub(crate) fn round_to(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let scale = 10f64.powi(decimals as i32);
    let rounded = if scale.is_finite() {
        (value * scale).round_ties_even() / scale
    } else {
        format!("{:.*}", decimals, value)
            .parse::<f64>()
            .unwrap_or(value)
    };
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Drop points whose date falls inside any `(start, end)` noise range.
/// `end` may be `None` (open-ended); ranges are inclusive on both ends.
pub fn exclude_ranges(points: &[Point], ranges: &[DateRange]) -> Vec<Point> {
    points
        .iter()
        .copied()
        .filter(|(d, _)| {
            !ranges.iter().any(|(start, end)| match end {
                None => d >= start,
                Some(end) => start <= d && d <= end,
            })
        })
        .collect()
}

/// Trailing rolling mean over a calendar-day window.
pub fn rolling_mean_by_date(points: &[Point], window_days: i64) -> CoreResult<Vec<Point>> {
    if window_days < 1 {
        return Err(CoreError::Validation(
            "window_days must be >= 1".to_string(),
        ));
    }
    let mut pts: Vec<Point> = points.to_vec();
    pts.sort_by_key(|p| p.0);
    let mut out = Vec::with_capacity(pts.len());
    let mut lo = 0usize;
    let mut running = 0.0f64;
    for (hi, (d, v)) in pts.iter().copied().enumerate() {
        running += v;
        let window_start = d
            .checked_sub((window_days - 1).days())
            .map_err(|e| CoreError::Validation(format!("window_days out of range: {e}")))?;
        while pts[lo].0 < window_start {
            running -= pts[lo].1;
            lo += 1;
        }
        let count = (hi - lo + 1) as f64;
        out.push((d, round_to(running / count, 3)));
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trend {
    pub slope_per_day: f64,
    pub intercept: f64,
    pub anchor: Date,
    pub n: usize,
}

impl Trend {
    pub fn slope_per_week(&self) -> f64 {
        self.slope_per_day * 7.0
    }

    pub fn value_on(&self, d: Date) -> f64 {
        let days = (d - self.anchor).get_days() as f64;
        self.intercept + self.slope_per_day * days
    }
}

/// Least-squares line through the points. Returns `None` when there aren't at
/// least two points on two distinct dates.
pub fn fit_trend(points: &[Point], exclude: Option<&[DateRange]>) -> Option<Trend> {
    let mut pts: Vec<Point> = match exclude {
        Some(ranges) if !ranges.is_empty() => exclude_ranges(points, ranges),
        _ => points.to_vec(),
    };
    pts.sort_by_key(|p| p.0);
    if pts.len() < 2 {
        return None;
    }
    let anchor = pts[0].0;
    let xs: Vec<f64> = pts
        .iter()
        .map(|(d, _)| (*d - anchor).get_days() as f64)
        .collect();
    let ys: Vec<f64> = pts.iter().map(|(_, v)| *v).collect();
    if xs.windows(2).all(|w| w[0] == w[1]) {
        return None; // all on one date -> no slope
    }

    let n = xs.len() as f64;
    let sum_x: f64 = xs.iter().sum();
    let sum_y: f64 = ys.iter().sum();
    let sum_xx: f64 = xs.iter().map(|x| x * x).sum();
    let sum_xy: f64 = xs.iter().zip(ys.iter()).map(|(x, y)| x * y).sum();
    let denom = n * sum_xx - sum_x * sum_x;
    if denom == 0.0 || !denom.is_finite() {
        return None;
    }
    let slope = (n * sum_xy - sum_x * sum_y) / denom;
    let intercept = (sum_y - slope * sum_x) / n;
    Some(Trend {
        slope_per_day: slope,
        intercept,
        anchor,
        n: pts.len(),
    })
}

/// The date a series sitting at `level` on `level_date` reaches `target_value`
/// when it keeps moving at `slope_per_day`.
pub fn project_from_level(
    level: f64,
    level_date: Date,
    slope_per_day: Option<f64>,
    target_value: f64,
    max_days: i64,
) -> Option<Date> {
    let slope = slope_per_day?;
    if !slope.is_finite() || slope.abs() < FLAT_SLOPE_EPS {
        return None;
    }
    let gap = target_value - level;
    if gap == 0.0 || (gap > 0.0) != (slope > 0.0) {
        return None;
    }
    let days = gap / slope;
    if !days.is_finite() || days > max_days as f64 {
        return None;
    }
    // Python's round() returns an integer with banker's rounding.
    let rounded = days.round_ties_even() as i64;
    level_date.checked_add(rounded.max(1).days()).ok()
}

/// Least-squares line over the recent window only.
pub fn fit_trend_windowed(
    points: &[Point],
    window_days: Option<i64>,
    exclude: Option<&[DateRange]>,
) -> CoreResult<Option<Trend>> {
    if let Some(w) = window_days {
        if w < 1 {
            return Err(CoreError::Validation(
                "window_days must be >= 1".to_string(),
            ));
        }
    }
    let mut pts: Vec<Point> = match exclude {
        Some(ranges) if !ranges.is_empty() => exclude_ranges(points, ranges),
        _ => points.to_vec(),
    };
    pts.sort_by_key(|p| p.0);
    if pts.is_empty() {
        return Ok(None);
    }
    if let Some(w) = window_days {
        let start = pts[pts.len() - 1]
            .0
            .checked_sub((w - 1).days())
            .map_err(|e| CoreError::Validation(format!("window_days out of range: {e}")))?;
        pts.retain(|p| p.0 >= start);
    }
    Ok(fit_trend(&pts, None))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrendSummary {
    pub trend: Option<Trend>,
    pub rolling_last: Point,
    pub projection_date: Option<Date>,
}

/// Windowed slope + latest rolling mean + projected target date for one series.
pub fn trend_summary(
    points: &[Point],
    fit_window_days: Option<i64>,
    rolling_window_days: i64,
    target: Option<f64>,
    fallback_to_all: bool,
) -> CoreResult<Option<TrendSummary>> {
    let mut pts: Vec<Point> = points.to_vec();
    pts.sort_by_key(|p| p.0);
    if pts.is_empty() {
        return Ok(None);
    }
    let mut trend = fit_trend_windowed(&pts, fit_window_days, None)?;
    if trend.is_none() && fallback_to_all && fit_window_days.is_some() {
        trend = fit_trend(&pts, None);
    }
    let rolling = rolling_mean_by_date(&pts, rolling_window_days)?;
    let rolling_last = *rolling
        .last()
        .ok_or_else(|| CoreError::Internal("rolling mean returned no points".to_string()))?;
    let projection_date = match (target, trend) {
        (Some(t), Some(tr)) => project_from_level(
            rolling_last.1,
            rolling_last.0,
            Some(tr.slope_per_day),
            t,
            730,
        ),
        _ => None,
    };
    Ok(Some(TrendSummary {
        trend,
        rolling_last,
        projection_date,
    }))
}

/// Project the date the trend crosses `target_value`.
pub fn project_date_for_value(
    points: &[Point],
    target_value: f64,
    exclude: Option<&[DateRange]>,
    max_days: i64,
) -> Option<Date> {
    let mut pts: Vec<Point> = match exclude {
        Some(ranges) if !ranges.is_empty() => exclude_ranges(points, ranges),
        _ => points.to_vec(),
    };
    pts.sort_by_key(|p| p.0);
    let trend = fit_trend(&pts, None)?;
    if !trend.slope_per_day.is_finite() || trend.slope_per_day.abs() < FLAT_SLOPE_EPS {
        return None;
    }
    let last_date = pts[pts.len() - 1].0;
    let current = trend.value_on(last_date);

    let days_from_anchor = (target_value - trend.intercept) / trend.slope_per_day;
    if !days_from_anchor.is_finite() || days_from_anchor.abs() > (max_days + 36500) as f64 {
        return None;
    }
    let crossing = trend
        .anchor
        .checked_add((days_from_anchor.round_ties_even() as i64).days())
        .ok()?;
    if crossing <= last_date {
        return None;
    }
    let moving_toward = (target_value < current && trend.slope_per_day < 0.0)
        || (target_value > current && trend.slope_per_day > 0.0);
    if !moving_toward {
        return None;
    }
    if i64::from((crossing - last_date).get_days()) > max_days {
        return None;
    }
    Some(crossing)
}

/// Body-fat % via the US Navy method (centimetre inputs).
pub fn navy_body_fat_pct(
    waist_cm: f64,
    neck_cm: f64,
    height_cm: f64,
    sex: &str,
    hips_cm: Option<f64>,
) -> CoreResult<f64> {
    if !waist_cm.is_finite() || !neck_cm.is_finite() || !height_cm.is_finite() {
        return Err(CoreError::Validation(
            "measurements must be finite numbers".to_string(),
        ));
    }
    if height_cm <= 0.0 {
        return Err(CoreError::Validation(
            "height_cm must be positive".to_string(),
        ));
    }
    let denom = if sex == "female" {
        let hips = hips_cm.ok_or_else(|| {
            CoreError::Validation("hips_cm is required for the female formula".to_string())
        })?;
        if !hips.is_finite() {
            return Err(CoreError::Validation(
                "hips_cm must be a finite number".to_string(),
            ));
        }
        let inner = waist_cm + hips - neck_cm;
        if !inner.is_finite() || inner <= 0.0 {
            return Err(CoreError::Validation(
                "waist + hips - neck must be positive".to_string(),
            ));
        }
        1.29579 - 0.35004 * inner.log10() + 0.22100 * height_cm.log10()
    } else {
        let inner = waist_cm - neck_cm;
        if !inner.is_finite() || inner <= 0.0 {
            return Err(CoreError::Validation(
                "waist - neck must be positive".to_string(),
            ));
        }
        1.0324 - 0.19077 * inner.log10() + 0.15456 * height_cm.log10()
    };
    if !denom.is_finite() || denom <= 0.0 {
        return Err(CoreError::Validation(
            "degenerate measurements (non-positive denominator)".to_string(),
        ));
    }
    let bf = 495.0 / denom - 450.0;
    if !bf.is_finite() {
        return Err(CoreError::Validation(
            "degenerate measurements (non-finite result)".to_string(),
        ));
    }
    Ok(round_to(bf, 2))
}

/// Lean body mass from weight + body-fat %.
pub fn lean_body_mass_kg(weight_kg: f64, body_fat_pct: f64) -> f64 {
    round_to(weight_kg * (1.0 - body_fat_pct / 100.0), 2)
}
