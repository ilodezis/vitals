//! The doctor document's one chart — weight, drawn as inline SVG by hand.
//!
//! Ported from `vitals/services/share_chart.py`. Pure functions, no DB, no
//! dependencies. Colours are literal hex: the markup travels into an `.html`
//! file that has no stylesheet and gets printed on paper.

use crate::util;
use jiff::civil::Date;
use serde_json::Value;
use vitals_core::timeutils::parse_date;

const LINE: &str = "#b45309"; // moving average — the line to read
const DOTS: &str = "#a8a29e"; // individual weigh-ins — context, not the signal
const AXIS: &str = "#d6d3d1";
const TEXT: &str = "#57534e";
const GRID: &str = "#ededeb";

/// A round step that lands roughly four gridlines across `span`.
pub fn nice_step(span: f64) -> f64 {
    if span <= 0.0 {
        return 1.0;
    }
    let raw = span / 4.0;
    let magnitude = 10f64.powf(raw.log10().floor());
    for factor in [1.0_f64, 2.0, 2.5, 5.0] {
        if raw <= factor * magnitude {
            return factor * magnitude;
        }
    }
    10.0 * magnitude
}

/// `[(iso, value)]` → `[(date, value)]`, sorted, junk dropped.
///
/// A snapshot is JSON, so a point arrives as a two-element list; anything that
/// doesn't look like one is skipped rather than raising.
pub fn parse_points(points: &[Value]) -> Vec<(Date, f64)> {
    let mut out: Vec<(Date, f64)> = Vec::new();
    for item in points {
        let Some(arr) = item.as_array() else {
            continue;
        };
        let (Some(day), Some(value)) = (arr.first(), arr.get(1)) else {
            continue;
        };
        let Some(day_str) = day.as_str() else {
            continue;
        };
        let Some(d) = parse_date(day_str) else {
            continue;
        };
        let Some(v) = json_float(value) else {
            continue;
        };
        out.push((d, v));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    out
}

fn json_float(value: &Value) -> Option<f64> {
    util::as_f64(Some(value))
}

/// Axis label: no trailing ".0" on a whole number of kilograms.
pub fn fmt_tick(value: f64) -> String {
    util::fmt_g(value)
}

/// Escape text before interpolating it into SVG XML nodes or attributes.
#[allow(dead_code)]
fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Weigh-ins plus their moving average as one standalone `<svg>` string.
///
/// Empty input renders nothing at all; a single reading renders as one dot
/// rather than dividing by a zero span.
pub fn weight_svg(points: &[Value], ma_points: &[Value], width: u32, height: u32) -> String {
    weight_svg_opt(Some(points), Some(ma_points), width, height)
}

/// Convenience entry point matching the Python defaults (`680 × 240`).
pub fn weight_svg_default(points: Option<&[Value]>, ma_points: Option<&[Value]>) -> String {
    weight_svg_opt(points, ma_points, 680, 240)
}

pub fn weight_svg_opt(
    points: Option<&[Value]>,
    ma_points: Option<&[Value]>,
    width: u32,
    height: u32,
) -> String {
    let raw = parse_points(points.unwrap_or(&[]));
    let ma = parse_points(ma_points.unwrap_or(&[]));
    if raw.is_empty() && ma.is_empty() {
        return String::new();
    }

    let pad_l = 46.0_f64;
    let pad_r = 12.0_f64;
    let pad_t = 12.0_f64;
    let pad_b = 26.0_f64;
    let w = width as f64;
    let h = height as f64;
    let plot_w = w - pad_l - pad_r;
    let plot_h = h - pad_t - pad_b;

    let mut values: Vec<f64> = raw.iter().map(|(_, v)| *v).collect();
    values.extend(ma.iter().map(|(_, v)| *v));
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for v in values {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    if hi - lo < 0.5 {
        lo -= 0.5;
        hi += 0.5;
    }
    let step = nice_step(hi - lo);
    let mut y_lo = (lo / step).floor() * step;
    let mut y_hi = (hi / step).ceil() * step;
    if !y_lo.is_finite() || !y_hi.is_finite() || y_hi <= y_lo {
        let delta = if step.is_finite() && step > 0.0 {
            step
        } else {
            1.0
        };
        y_lo = lo - delta;
        y_hi = hi + delta;
        if y_hi <= y_lo {
            return String::new();
        }
    }

    let mut days: Vec<Date> = raw.iter().map(|(d, _)| *d).collect();
    days.extend(ma.iter().map(|(d, _)| *d));
    let x_lo = *days.iter().min().unwrap_or(&Date::MIN);
    let x_hi = *days.iter().max().unwrap_or(&Date::MAX);
    let x_span = (x_hi - x_lo).get_days() as f64;

    let sx = |d: Date| -> f64 {
        if x_span == 0.0 {
            pad_l + plot_w / 2.0
        } else {
            pad_l + (d - x_lo).get_days() as f64 / x_span * plot_w
        }
    };
    let sy = |value: f64| -> f64 { pad_t + (y_hi - value) / (y_hi - y_lo) * plot_h };

    let mut parts: Vec<String> = Vec::new();
    parts.push(format!(
        "<svg class=\"doc-chart\" viewBox=\"0 0 {width} {height}\" width=\"100%\" preserveAspectRatio=\"xMidYMid meet\" xmlns=\"http://www.w3.org/2000/svg\" role=\"img\">"
    ));

    // Y gridlines + labels.
    let ticks = ((y_hi - y_lo) / step).round_ties_even() as i64;
    for i in 0..=ticks {
        let value = y_lo + i as f64 * step;
        let y = sy(value);
        parts.push(format!(
            "<line x1=\"{pad_l}\" y1=\"{y:.1}\" x2=\"{}\" y2=\"{y:.1}\" stroke=\"{GRID}\" stroke-width=\"1\"/>",
            width as f64 - pad_r
        ));
        parts.push(format!(
            "<text x=\"{}\" y=\"{:.1}\" text-anchor=\"end\" font-size=\"10\" fill=\"{TEXT}\">{}</text>",
            pad_l - 8.0,
            y + 3.5,
            fmt_tick(value)
        ));
    }

    // X labels — at most five dates, spaced so short labels never collide.
    let mut label_days: Vec<Date> = days.clone();
    label_days.sort();
    label_days.dedup();
    if label_days.len() > 5 {
        let stride = (label_days.len() - 1) as f64 / 4.0;
        let mut picked: Vec<Date> = Vec::with_capacity(5);
        for i in 0..5 {
            let idx = (i as f64 * stride).round_ties_even() as usize;
            if let Some(d) = label_days.get(idx) {
                picked.push(*d);
            }
        }
        label_days = picked;
    }
    for ordinal in label_days {
        parts.push(format!(
            "<text x=\"{:.1}\" y=\"{}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{TEXT}\">{:02}.{:02}</text>",
            sx(ordinal),
            height - 8,
            ordinal.day(),
            ordinal.month()
        ));
    }
    parts.push(format!(
        "<line x1=\"{pad_l:.0}\" y1=\"{:.0}\" x2=\"{:.0}\" y2=\"{:.0}\" stroke=\"{AXIS}\" stroke-width=\"1\"/>",
        pad_t + plot_h,
        width as f64 - pad_r,
        pad_t + plot_h
    ));

    for (ordinal, value) in &raw {
        parts.push(format!(
            "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"2\" fill=\"{DOTS}\"/>",
            sx(*ordinal),
            sy(*value)
        ));
    }

    if ma.len() >= 2 {
        let path = ma
            .iter()
            .map(|(d, v)| format!("{:.1},{:.1}", sx(*d), sy(*v)))
            .collect::<Vec<_>>()
            .join(" ");
        parts.push(format!(
            "<polyline points=\"{path}\" fill=\"none\" stroke=\"{LINE}\" stroke-width=\"2\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>"
        ));
    } else if ma.len() == 1 {
        let (d, v) = ma[0];
        parts.push(format!(
            "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"3\" fill=\"{LINE}\"/>",
            sx(d),
            sy(v)
        ));
    }

    parts.push("</svg>".to_string());
    parts.concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nice_step_matches_python() {
        assert_eq!(nice_step(0.0), 1.0);
        assert_eq!(nice_step(-1.0), 1.0);
        assert_eq!(nice_step(3.0), 1.0);
        assert_eq!(nice_step(8.0), 2.0);
        assert_eq!(nice_step(10.0), 2.5);
        assert_eq!(nice_step(20.0), 5.0);
        assert_eq!(nice_step(100.0), 25.0);
    }

    #[test]
    fn parse_points_rejects_non_finite_and_booleans() {
        let pts = vec![
            serde_json::json!(["2026-06-01", "NaN"]),
            serde_json::json!(["2026-06-02", "inf"]),
            serde_json::json!(["2026-06-03", true]),
            serde_json::json!(["2026-06-04", 82.5]),
        ];
        let parsed = parse_points(&pts);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].1, 82.5);
    }

    #[test]
    fn escape_xml_handles_special_chars() {
        assert_eq!(
            escape_xml("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }
}
