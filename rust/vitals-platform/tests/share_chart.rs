//! The doctor document's weight chart — pure geometry, no DB.
//! Ported from `tests/test_share_chart.py`, plus a byte-for-byte golden.

use serde_json::json;
use vitals_platform::share_chart::{nice_step, weight_svg, weight_svg_default};

const GOLDEN: &str = r##"<svg class="doc-chart" viewBox="0 0 680 240" width="100%" preserveAspectRatio="xMidYMid meet" xmlns="http://www.w3.org/2000/svg" role="img"><line x1="46" y1="214.0" x2="668" y2="214.0" stroke="#ededeb" stroke-width="1"/><text x="38" y="217.5" text-anchor="end" font-size="10" fill="#57534e">86.5</text><line x1="46" y1="163.5" x2="668" y2="163.5" stroke="#ededeb" stroke-width="1"/><text x="38" y="167.0" text-anchor="end" font-size="10" fill="#57534e">87</text><line x1="46" y1="113.0" x2="668" y2="113.0" stroke="#ededeb" stroke-width="1"/><text x="38" y="116.5" text-anchor="end" font-size="10" fill="#57534e">87.5</text><line x1="46" y1="62.5" x2="668" y2="62.5" stroke="#ededeb" stroke-width="1"/><text x="38" y="66.0" text-anchor="end" font-size="10" fill="#57534e">88</text><line x1="46" y1="12.0" x2="668" y2="12.0" stroke="#ededeb" stroke-width="1"/><text x="38" y="15.5" text-anchor="end" font-size="10" fill="#57534e">88.5</text><text x="46.0" y="232" text-anchor="middle" font-size="10" fill="#57534e">01.05</text><text x="357.0" y="232" text-anchor="middle" font-size="10" fill="#57534e">08.05</text><text x="668.0" y="232" text-anchor="middle" font-size="10" fill="#57534e">15.05</text><line x1="46" y1="214" x2="668" y2="214" stroke="#d6d3d1" stroke-width="1"/><circle cx="46.0" cy="22.1" r="2" fill="#a8a29e"/><circle cx="357.0" cy="72.6" r="2" fill="#a8a29e"/><circle cx="668.0" cy="203.9" r="2" fill="#a8a29e"/><polyline points="357.0,52.4 668.0,143.3" fill="none" stroke="#b45309" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/></svg>"##;

#[test]
fn renders_a_well_formed_svg_and_matches_the_python_bytes() {
    let points = vec![
        json!(["2026-05-01", 88.4]),
        json!(["2026-05-08", 87.9]),
        json!(["2026-05-15", 86.6]),
    ];
    let ma = vec![json!(["2026-05-08", 88.1]), json!(["2026-05-15", 87.2])];
    let svg = weight_svg_default(Some(&points), Some(&ma));
    assert_eq!(svg, GOLDEN);
    assert!(svg.starts_with("<svg") && svg.ends_with("</svg>"));
    assert_eq!(svg.matches("<svg").count(), 1);
    assert!(svg.contains("<polyline"));
}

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

fn coords(svg: &str) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let mut rest = svg;
    while let Some(start) = rest.find("<circle cx=\"") {
        rest = &rest[start + "<circle cx=\"".len()..];
        let Some(x_end) = rest.find('"') else { break };
        let x = rest[..x_end].parse::<f64>().unwrap_or(0.0);
        let after_x = &rest[x_end + 1..];
        let Some(cy) = after_x.find("cy=\"") else {
            break;
        };
        let after_cy = &after_x[cy + 4..];
        let Some(y_end) = after_cy.find('"') else {
            break;
        };
        let y = after_cy[..y_end].parse::<f64>().unwrap_or(0.0);
        out.push((x, y));
        rest = &after_cy[y_end + 1..];
    }
    let mut rest = svg;
    while let Some(start) = rest.find("<polyline points=\"") {
        rest = &rest[start + "<polyline points=\"".len()..];
        let Some(end) = rest.find('"') else { break };
        for pair in rest[..end].split(' ') {
            let mut parts = pair.split(',');
            let x = parts.next().and_then(|v| v.parse::<f64>().ok());
            let y = parts.next().and_then(|v| v.parse::<f64>().ok());
            if let (Some(x), Some(y)) = (x, y) {
                out.push((x, y));
            }
        }
        rest = &rest[end + 1..];
    }
    out
}

#[test]
fn every_point_lands_inside_the_viewbox() {
    let points: Vec<_> = (1..=28)
        .map(|d| json!([format!("2026-01-{d:02}"), 90.0 - d as f64 * 0.2]))
        .collect();
    let ma: Vec<_> = (7..=28)
        .map(|d| json!([format!("2026-01-{d:02}"), 90.0 - d as f64 * 0.15]))
        .collect();
    let svg = weight_svg_default(Some(&points), Some(&ma));
    assert!(svg.contains("viewBox=\"0 0 680 240\""));
    let drawn = coords(&svg);
    assert!(!drawn.is_empty());
    assert!(drawn
        .iter()
        .all(|(x, y)| (0.0..=680.0).contains(x) && (0.0..=240.0).contains(y)));
}

#[test]
fn empty_input_draws_nothing() {
    assert_eq!(weight_svg_default(Some(&[]), Some(&[])), "");
    assert_eq!(weight_svg_default(None, None), "");
}

#[test]
fn single_reading_does_not_divide_by_zero() {
    let svg = weight_svg(&[json!(["2026-03-04", 84.0])], &[], 680, 240);
    assert!(svg.starts_with("<svg"));
    assert_eq!(coords(&svg).len(), 1);
}

#[test]
fn flat_series_keeps_the_line_off_the_axis() {
    let svg = weight_svg(
        &[json!(["2026-02-01", 80.0]), json!(["2026-02-08", 80.0])],
        &[],
        680,
        240,
    );
    let ys: Vec<f64> = coords(&svg).into_iter().map(|(_, y)| y).collect();
    assert_eq!(ys.len(), 2);
    assert!((ys[0] - ys[1]).abs() < f64::EPSILON);
    assert!(ys[0] > 0.0 && ys[0] < 240.0);
}

#[test]
fn malformed_points_are_skipped_not_raised() {
    let svg = weight_svg(
        &[
            json!(["not-a-date", 80.0]),
            json!(["2026-02-01", 80.0]),
            json!(["2026-02-08", 81.0]),
        ],
        &[],
        680,
        240,
    );
    assert!(svg.starts_with("<svg"));
    assert_eq!(coords(&svg).len(), 2);
}
