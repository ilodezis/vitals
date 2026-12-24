//! Broadcasting climate metrics to a GeekMagic HelloCubic-Lite display on the LAN.
//!
//! Python renders a 240x240 baseline JPEG at 2x supersampling with Pillow. The
//! Rust port draws the same layout (16-block radial LED arc around a giant CO2
//! figure, a trend/ETA or window action inside the arc mouth, large temperature
//! and humidity readouts) with the `image` crate and a compact bitmap font, then
//! Lanczos-downscales to 240x240 and encodes baseline JPEG quality 85. Byte-for-
//! byte parity with Pillow is not attempted; the layout, colours, state
//! signature/dedupe logic and HTTP contract match.
//!
//! Ported from `vitals/services/environment/cubic.py`.

use jiff::Timestamp;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use image::{Rgb, RgbImage};
use vitals_core::timeutils::{now_utc, to_local_naive};
use vitals_core::CoreResult;
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::{language_service, modules_service};

use crate::config;
use crate::live;
use crate::settings::{self as env_settings, EnvSettings};
use crate::types::{
    STATUS_NEVER, STATUS_ONLINE, STATUS_STALE, ZONE_BAD, ZONE_GOOD, ZONE_OK, ZONE_WARN,
};
use crate::util::{py_g, py_int, py_round_int, py_round_int_f64};

pub const CUBIC_BUFFER_KEY: &str = "environment:cubic:buffer";
pub const CUBIC_LAST_STATE_KEY: &str = "environment:cubic:state";
pub const CUBIC_STATE_TTL: u64 = 3600;

// Canvas geometry: render at 2x (480x480) and Lanczos-downscale to 240x240.
const W: u32 = 240;
const H: u32 = 240;
const SCALE: f32 = 2.0;
const LAYOUT_VERSION: &str = "v=3";

// Radial LED arc geometry (240° sweep around the hero CO2 figure).
const ARC_CX: f32 = 120.0;
const ARC_CY: f32 = 106.0;
const ARC_R_IN: f32 = 84.0;
const ARC_R_OUT: f32 = 98.0;
const ARC_START_DEG: f32 = 150.0;
const ARC_END_DEG: f32 = 390.0;
const ARC_BLOCKS: i64 = 16;
const ARC_GAP_DEG: f32 = 4.0;

type Rgb8 = [u8; 3];

const BG: Rgb8 = [0, 0, 0];
const C_GOOD: Rgb8 = [46, 232, 138];
const C_OK: Rgb8 = [212, 228, 76];
const C_WARN: Rgb8 = [255, 172, 46];
const C_BAD: Rgb8 = [255, 76, 98];
const C_COOL: Rgb8 = [86, 204, 242];
const C_HOT: Rgb8 = [255, 118, 84];
const C_DRY: Rgb8 = [255, 152, 56];
const C_HI: Rgb8 = [246, 248, 252];
const C_MID: Rgb8 = [168, 180, 196];
const C_DIM: Rgb8 = [96, 108, 124];
const C_OFF: Rgb8 = [34, 38, 46];

fn zone_color(zone: &str) -> Rgb8 {
    match zone {
        ZONE_GOOD => C_GOOD,
        ZONE_OK => C_OK,
        ZONE_WARN => C_WARN,
        ZONE_BAD => C_BAD,
        _ => C_MID,
    }
}

struct CopyTable {
    window: &'static str,
    min_unit: &'static str,
    stale: &'static str,
    offline: &'static str,
    no_data: &'static str,
}

static COPY_RU: CopyTable = CopyTable {
    window: "ОКНО",
    min_unit: "м",
    stale: "СТАРО",
    offline: "НЕТ СВЯЗИ",
    no_data: "НЕТ ДАННЫХ",
};

static COPY_EN: CopyTable = CopyTable {
    window: "OPEN",
    min_unit: "m",
    stale: "STALE",
    offline: "OFFLINE",
    no_data: "NO DATA",
};

fn copy_for(lang: &str) -> &'static CopyTable {
    if lang == "ru" {
        &COPY_RU
    } else {
        &COPY_EN
    }
}

// ── Change-logging ────────────────────────────────────────────────────────────

static CHANGE_LOG: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Logs a channel's outcome only when it changes. The job ticks every 30 s: a
/// display that stays unreachable must not repeat the same warning all night,
/// and a failure must not hide at debug level either.
pub fn note_change(channel: &str, outcome: &str, detail: &str) {
    let previous = match CHANGE_LOG.lock() {
        Ok(mut guard) => guard.insert(channel.to_string(), outcome.to_string()),
        Err(_) => None,
    };
    if previous.as_deref() == Some(outcome) {
        return;
    }
    if outcome == "ok" {
        if previous.is_some() {
            tracing::info!("HelloCubic {channel} recovered");
        }
        return;
    }
    if detail.is_empty() {
        tracing::warn!("HelloCubic {channel}: {outcome}");
    } else {
        tracing::warn!("HelloCubic {channel}: {outcome} ({detail})");
    }
}

pub fn reset_change_log() {
    if let Ok(mut guard) = CHANGE_LOG.lock() {
        guard.clear();
    }
}

// ── Pure logic ────────────────────────────────────────────────────────────────

pub fn zone_for(co2: f64, cfg: &EnvSettings) -> String {
    live::co2_zone(Some(co2), cfg)
}

fn arc_bounds(cfg: &EnvSettings) -> (f64, f64) {
    let lo = 400.0_f64;
    let hi = ((cfg.co2_bad as f64) + 320.0).max(1720.0);
    (lo, hi)
}

/// Human-friendly ETA in minutes (1..60), bucketed by 5 min above 15 min so
/// flash writes are not triggered every minute.
pub fn round_eta(mins: f64) -> Option<i64> {
    let mut m = py_round_int(mins);
    if !(1..=60).contains(&m) {
        return None;
    }
    if m > 15 {
        m = py_round_int(m as f64 / 5.0) * 5;
    }
    Some(m)
}

/// How many of the 16 arc blocks a CO2 value lights up (pure, testable).
pub fn arc_lit(co2: Option<f64>, cfg: &EnvSettings) -> i64 {
    let (lo, hi) = arc_bounds(cfg);
    let span = hi - lo;
    match co2 {
        None => 0,
        Some(co2) => {
            let frac = ((co2 - lo) / span).clamp(0.0, 1.0);
            ((frac * ARC_BLOCKS as f64).ceil() as i64).clamp(1, ARC_BLOCKS)
        }
    }
}

fn sig_part<F: Fn(f64) -> String>(value: Option<f64>, fmt: F) -> String {
    match value {
        None => "-".to_string(),
        Some(v) => fmt(v),
    }
}

/// Rounded state signature used to dedupe flash uploads.
#[allow(clippy::too_many_arguments)]
pub fn build_state_sig(
    co2: Option<f64>,
    temp: Option<f64>,
    rh: Option<f64>,
    trend: &str,
    co2_zone: &str,
    stale: bool,
    slope_ppm_per_h: Option<f64>,
    lang: &str,
    settings: Option<&EnvSettings>,
) -> String {
    let mut parts: Vec<String> = vec![
        sig_part(co2, |v| (py_round_int(v / 5.0) * 5).to_string()),
        sig_part(temp, |v| format!("{:.1}", py_round_int_f64(v * 5.0) / 5.0)),
        sig_part(rh, |v| py_int(v).to_string()),
        trend.to_string(),
        co2_zone.to_string(),
    ];
    if stale {
        parts.push("stale".to_string());
    }
    if let Some(slope) = slope_ppm_per_h {
        let q_slope = if slope.abs() < 40.0 {
            0
        } else {
            py_round_int(slope / 20.0) * 20
        };
        parts.push(format!("s={q_slope}"));
    }
    if lang != "en" {
        parts.push(format!("l={lang}"));
    }
    if let Some(settings) = settings {
        if *settings != EnvSettings::default() {
            parts.push(format!(
                "t={},{},{},{},{},{},{},{}",
                settings.co2_ok_max,
                settings.co2_warn,
                settings.co2_bad,
                py_g(settings.temp_day_min),
                py_g(settings.temp_day_max),
                py_g(settings.rh_min),
                py_g(settings.rh_max),
                py_g(settings.rh_alert_low),
            ));
        }
    }
    if slope_ppm_per_h.is_some() || settings.is_some() || lang != "en" {
        parts.push(LAYOUT_VERSION.to_string());
    }
    parts.join(":")
}

/// Status frame signature (deduped like a reading).
pub fn status_sig(label: &str, since: Option<&str>, lang: &str) -> String {
    let mut sig = format!("status:{label}:{}", since.unwrap_or(""));
    if lang != "en" {
        sig.push_str(&format!(":{lang}:{LAYOUT_VERSION}"));
    }
    sig
}

// ── Bitmap font (5x7) ─────────────────────────────────────────────────────────

const FALLBACK_GLYPH: [&str; 7] = [
    "11111", "10001", "00110", "00100", "00100", "00000", "00100",
];

fn glyph(ch: char) -> [&'static str; 7] {
    match ch {
        // Cyrillic glyphs with distinct shapes (avoid mangled Latin lookalikes).
        'Д' => [
            "00110", "01010", "01010", "01010", "01010", "11111", "10001",
        ],
        'И' => [
            "10001", "10011", "10101", "10101", "11001", "10001", "10001",
        ],
        'Я' => [
            "01111", "10001", "10001", "01111", "00101", "01001", "10001",
        ],
        'Ы' => [
            "10001", "10001", "11101", "10011", "10011", "10011", "11101",
        ],
        'З' => [
            "01110", "10001", "00001", "00110", "00001", "10001", "01110",
        ],
        'Г' => [
            "11111", "10000", "10000", "10000", "10000", "10000", "10000",
        ],
        'м' | 'm' => [
            "00000", "00000", "10001", "11011", "10101", "10001", "10001",
        ],
        other => {
            let mapped = match other {
                'О' => 'O',
                'К' => 'K',
                'Н' => 'H',
                'Е' => 'E',
                'Т' => 'T',
                'А' => 'A',
                'С' => 'C',
                'В' => 'B',
                'Р' => 'P',
                'М' => 'M',
                'Х' => 'X',
                'У' => 'Y',
                '−' => '-',
                c => c,
            };
            latin_glyph(mapped)
        }
    }
}

fn latin_glyph(ch: char) -> [&'static str; 7] {
    match ch {
        '0' => [
            "01110", "10001", "10011", "10101", "11001", "10001", "01110",
        ],
        '1' => [
            "00100", "01100", "00100", "00100", "00100", "00100", "01110",
        ],
        '2' => [
            "01110", "10001", "00001", "00010", "00100", "01000", "11111",
        ],
        '3' => [
            "11110", "00001", "00001", "01110", "00001", "00001", "11110",
        ],
        '4' => [
            "00010", "00110", "01010", "10010", "11111", "00010", "00010",
        ],
        '5' => [
            "11111", "10000", "11110", "00001", "00001", "10001", "01110",
        ],
        '6' => [
            "00110", "01000", "10000", "11110", "10001", "10001", "01110",
        ],
        '7' => [
            "11111", "00001", "00010", "00100", "01000", "01000", "01000",
        ],
        '8' => [
            "01110", "10001", "10001", "01110", "10001", "10001", "01110",
        ],
        '9' => [
            "01110", "10001", "10001", "01111", "00001", "00010", "01100",
        ],
        '-' => [
            "00000", "00000", "00000", "11111", "00000", "00000", "00000",
        ],
        '.' => [
            "00000", "00000", "00000", "00000", "00000", "00110", "00110",
        ],
        ',' => [
            "00000", "00000", "00000", "00000", "00110", "00100", "01000",
        ],
        '°' => [
            "01100", "10010", "01100", "00000", "00000", "00000", "00000",
        ],
        '%' => [
            "11001", "11010", "00100", "01000", "10110", "00110", "00000",
        ],
        '+' => [
            "00000", "00100", "00100", "11111", "00100", "00100", "00000",
        ],
        '~' => [
            "00000", "00000", "01000", "10101", "00010", "00000", "00000",
        ],
        ':' => [
            "00000", "00110", "00110", "00000", "00110", "00110", "00000",
        ],
        ' ' => [
            "00000", "00000", "00000", "00000", "00000", "00000", "00000",
        ],
        'A' => [
            "01110", "10001", "10001", "11111", "10001", "10001", "10001",
        ],
        'B' => [
            "11110", "10001", "10001", "11110", "10001", "10001", "11110",
        ],
        'C' => [
            "01110", "10001", "10000", "10000", "10000", "10001", "01110",
        ],
        'D' => [
            "11110", "10001", "10001", "10001", "10001", "10001", "11110",
        ],
        'E' => [
            "11111", "10000", "10000", "11110", "10000", "10000", "11111",
        ],
        'F' => [
            "11111", "10000", "10000", "11110", "10000", "10000", "10000",
        ],
        'G' => [
            "01110", "10001", "10000", "10111", "10001", "10001", "01110",
        ],
        'H' => [
            "10001", "10001", "10001", "11111", "10001", "10001", "10001",
        ],
        'I' => [
            "01110", "00100", "00100", "00100", "00100", "00100", "01110",
        ],
        'K' => [
            "10001", "10010", "10100", "11000", "10100", "10010", "10001",
        ],
        'L' => [
            "10000", "10000", "10000", "10000", "10000", "10000", "11111",
        ],
        'M' => [
            "10001", "11011", "10101", "10101", "10001", "10001", "10001",
        ],
        'N' => [
            "10001", "11001", "10101", "10011", "10001", "10001", "10001",
        ],
        'O' => [
            "01110", "10001", "10001", "10001", "10001", "10001", "01110",
        ],
        'P' => [
            "11110", "10001", "10001", "11110", "10000", "10000", "10000",
        ],
        'R' => [
            "11110", "10001", "10001", "11110", "10100", "10010", "10001",
        ],
        'S' => [
            "01111", "10000", "10000", "01110", "00001", "00001", "11110",
        ],
        'T' => [
            "11111", "00100", "00100", "00100", "00100", "00100", "00100",
        ],
        'U' => [
            "10001", "10001", "10001", "10001", "10001", "10001", "01110",
        ],
        'V' => [
            "10001", "10001", "10001", "10001", "10001", "01010", "00100",
        ],
        'W' => [
            "10001", "10001", "10001", "10101", "10101", "10101", "01010",
        ],
        'X' => [
            "10001", "10001", "01010", "00100", "01010", "10001", "10001",
        ],
        'Y' => [
            "10001", "10001", "01010", "00100", "00100", "00100", "00100",
        ],
        'b' => [
            "10000", "10000", "11110", "10001", "10001", "10001", "11110",
        ],
        'r' => [
            "00000", "00000", "10110", "11001", "10000", "10000", "10000",
        ],
        _ => FALLBACK_GLYPH,
    }
}

fn text_size(text: &str, scale: f32) -> (f32, f32) {
    let chars = text.chars().count() as f32;
    let w = if chars == 0.0 {
        0.0
    } else {
        (chars * 6.0 - 1.0) * scale
    };
    (w, 7.0 * scale)
}

fn draw_text(img: &mut RgbImage, text: &str, x: f32, y: f32, scale: f32, color: Rgb8) {
    let mut cursor_x = x;
    for ch in text.chars() {
        let rows = glyph(ch);
        for (ry, row) in rows.iter().enumerate() {
            for (cx, bit) in row.chars().enumerate() {
                if bit == '1' {
                    let px = (cursor_x + cx as f32 * scale).round() as i32;
                    let py = (y + ry as f32 * scale).round() as i32;
                    fill_rect(
                        img,
                        px,
                        py,
                        ((cursor_x + (cx + 1) as f32 * scale).round() as i32).max(px + 1),
                        ((y + (ry + 1) as f32 * scale).round() as i32).max(py + 1),
                        color,
                    );
                }
            }
        }
        cursor_x += 6.0 * scale;
    }
}

fn draw_text_centered(
    img: &mut RgbImage,
    text: &str,
    cx: f32,
    cy: f32,
    target_height: f32,
    color: Rgb8,
) -> (f32, f32) {
    let scale = (target_height / 7.0).max(1.0);
    let (w, h) = text_size(text, scale);
    draw_text(img, text, cx - w / 2.0, cy - h / 2.0, scale, color);
    (w, h)
}

// ── Raster primitives ─────────────────────────────────────────────────────────

fn put_pixel(img: &mut RgbImage, x: i32, y: i32, color: Rgb8) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, Rgb(color));
    }
}

fn fill_rect(img: &mut RgbImage, x0: i32, y0: i32, x1: i32, y1: i32, color: Rgb8) {
    let x0 = x0.max(0) as u32;
    let y0 = y0.max(0) as u32;
    let x1 = (x1.max(0) as u32).min(img.width());
    let y1 = (y1.max(0) as u32).min(img.height());
    for y in y0..y1 {
        for x in x0..x1 {
            img.put_pixel(x, y, Rgb(color));
        }
    }
}

fn fill_ellipse(img: &mut RgbImage, cx: f32, cy: f32, rx: f32, ry: f32, color: Rgb8) {
    let x0 = (cx - rx).floor() as i32;
    let x1 = (cx + rx).ceil() as i32;
    let y0 = (cy - ry).floor() as i32;
    let y1 = (cy + ry).ceil() as i32;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = (x as f32 + 0.5 - cx) / rx.max(0.01);
            let dy = (y as f32 + 0.5 - cy) / ry.max(0.01);
            if dx * dx + dy * dy <= 1.0 {
                put_pixel(img, x, y, color);
            }
        }
    }
}

fn fill_polygon(img: &mut RgbImage, points: &[(f32, f32)], color: Rgb8) {
    if points.len() < 3 {
        return;
    }
    let min_y = points
        .iter()
        .map(|(_, y)| *y)
        .fold(f32::INFINITY, f32::min)
        .floor() as i32;
    let max_y = points
        .iter()
        .map(|(_, y)| *y)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as i32;
    for y in min_y..=max_y {
        let scan = y as f32 + 0.5;
        let mut nodes: Vec<f32> = Vec::new();
        let mut j = points.len() - 1;
        for i in 0..points.len() {
            let (xi, yi) = points[i];
            let (xj, yj) = points[j];
            if (yi <= scan && yj > scan) || (yj <= scan && yi > scan) {
                let x = xi + (scan - yi) / (yj - yi) * (xj - xi);
                nodes.push(x);
            }
            j = i;
        }
        nodes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut k = 0;
        while k + 1 < nodes.len() {
            let x0 = nodes[k].round() as i32;
            let x1 = nodes[k + 1].round() as i32;
            for x in x0..=x1 {
                put_pixel(img, x, y, color);
            }
            k += 2;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_wedge_block(
    img: &mut RgbImage,
    cx: f32,
    cy: f32,
    r_in: f32,
    r_out: f32,
    deg0: f32,
    deg1: f32,
    color: Rgb8,
) {
    let steps = 8;
    let mut outer: Vec<(f32, f32)> = Vec::new();
    let mut inner: Vec<(f32, f32)> = Vec::new();
    for k in 0..=steps {
        let d = deg0 + (deg1 - deg0) * (k as f32 / steps as f32);
        let rad = d.to_radians();
        let (sin_a, cos_a) = rad.sin_cos();
        outer.push(((cx + r_out * cos_a) * SCALE, (cy + r_out * sin_a) * SCALE));
        inner.push(((cx + r_in * cos_a) * SCALE, (cy + r_in * sin_a) * SCALE));
    }
    let mut poly = outer;
    inner.reverse();
    poly.extend(inner);
    fill_polygon(img, &poly, color);
}

fn draw_led_arc(
    img: &mut RgbImage,
    co2: Option<f64>,
    cfg: &EnvSettings,
    is_bad: bool,
    muted: bool,
) {
    let (lo, hi) = arc_bounds(cfg);
    let span = hi - lo;
    let lit = arc_lit(co2, cfg);
    let step_deg = (ARC_END_DEG - ARC_START_DEG) / ARC_BLOCKS as f32;

    for i in 0..ARC_BLOCKS {
        let d0 = ARC_START_DEG + i as f32 * step_deg + ARC_GAP_DEG * 0.5;
        let d1 = ARC_START_DEG + (i + 1) as f32 * step_deg - ARC_GAP_DEG * 0.5;
        let v_rep = lo + (i as f64 + 0.5) / ARC_BLOCKS as f64 * span;
        let bcol = zone_color(&zone_for(v_rep, cfg));
        let col = if i < lit {
            if muted {
                C_DIM
            } else if is_bad {
                C_BAD
            } else {
                bcol
            }
        } else if muted {
            C_OFF
        } else {
            [bcol[0] / 6, bcol[1] / 6, bcol[2] / 6]
        };
        draw_wedge_block(img, ARC_CX, ARC_CY, ARC_R_IN, ARC_R_OUT, d0, d1, col);
    }

    // Crisp white indicator dot on the leading lit LED block.
    if lit > 0 && !muted {
        let dm = ARC_START_DEG + (lit as f32 - 0.5) * step_deg;
        let rad = dm.to_radians();
        let (sin_a, cos_a) = rad.sin_cos();
        let rm = (ARC_R_IN + ARC_R_OUT) * 0.5;
        let lx = (ARC_CX + rm * cos_a) * SCALE;
        let ly = (ARC_CY + rm * sin_a) * SCALE;
        fill_ellipse(img, lx, ly, 2.6 * SCALE, 2.6 * SCALE, C_HI);
    }
}

fn draw_big_arrow(img: &mut RgbImage, cx: f32, cy: f32, direction: &str, color: Rgb8, size: f32) {
    let sz = size * SCALE;
    let x = cx * SCALE;
    let y = cy * SCALE;
    let pts = if direction == "up" {
        vec![
            (x, y - sz * 0.72),
            (x + sz * 0.88, y + sz * 0.62),
            (x - sz * 0.88, y + sz * 0.62),
        ]
    } else {
        vec![
            (x, y + sz * 0.72),
            (x + sz * 0.88, y - sz * 0.62),
            (x - sz * 0.88, y - sz * 0.62),
        ]
    };
    fill_polygon(img, &pts, color);
}

fn draw_dotted_divider(img: &mut RgbImage, y: f32) {
    let mut dx = 18;
    while dx < W as i32 - 16 {
        fill_ellipse(
            img,
            (dx as f32 - 1.5) * SCALE,
            y * SCALE,
            3.0 * SCALE,
            1.5 * SCALE,
            C_OFF,
        );
        dx += 12;
    }
}

fn encode_jpeg(img: &RgbImage) -> Result<Vec<u8>, String> {
    let resized = if img.width() != W || img.height() != H {
        image::imageops::resize(img, W, H, image::imageops::FilterType::Lanczos3)
    } else {
        img.clone()
    };
    let mut buf = Vec::new();
    let mut cursor = Cursor::new(&mut buf);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 85);
    encoder
        .encode_image(&resized)
        .map_err(|err| format!("jpeg encode failed: {err}"))?;
    Ok(buf)
}

/// Render a 240x240 baseline JPEG for the HelloCubic prism (1+3A Reactor HUD).
pub fn render_air_frame(frame: &AirFrame<'_>) -> Vec<u8> {
    match try_render_air_frame(frame) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::error!("HelloCubic air frame render failed: {err}");
            Vec::new()
        }
    }
}

/// Fallible variant of [`render_air_frame`] used by the uploader.
pub fn try_render_air_frame(frame: &AirFrame<'_>) -> Result<Vec<u8>, String> {
    let cfg = frame.settings.unwrap_or(&DEFAULT_SETTINGS);
    let copy = copy_for(frame.lang);
    let mut img = RgbImage::from_pixel(
        (W as f32 * SCALE) as u32,
        (H as f32 * SCALE) as u32,
        Rgb(BG),
    );

    let co2 = frame.co2;
    let zone = if co2.is_none() {
        "none".to_string()
    } else if matches!(frame.co2_zone, ZONE_GOOD | ZONE_OK | ZONE_WARN | ZONE_BAD) {
        frame.co2_zone.to_string()
    } else {
        zone_for(co2.unwrap_or(0.0), cfg)
    };
    let mut z_color = if co2.is_none() {
        C_MID
    } else {
        zone_color(&zone)
    };
    if frame.stale {
        z_color = C_MID;
    }

    let is_bad = zone == ZONE_BAD && !frame.stale;
    let moving_slope = !frame.stale
        && frame
            .slope_ppm_per_h
            .map(|slope| slope.abs() >= 40.0)
            .unwrap_or(false);
    let legacy_trend =
        !frame.stale && frame.slope_ppm_per_h.is_none() && matches!(frame.trend, "up" | "down");
    let has_sub_cue = is_bad || frame.stale || moving_slope || legacy_trend;

    // 1. Radial 16-block LED arc.
    draw_led_arc(&mut img, co2, cfg, is_bad, frame.stale || co2.is_none());

    // 2. Giant CO2 figure centered inside the arc.
    let co2_str = match co2 {
        None => "---".to_string(),
        Some(v) => format!("{}", (v.round_ties_even() as i64).max(0)),
    };
    let hero_size = if co2_str.len() >= 4 { 62.0 } else { 74.0 };
    let y_center = if has_sub_cue {
        ARC_CY - 6.0
    } else {
        ARC_CY + 3.0
    };
    draw_text_centered(
        &mut img,
        &co2_str,
        ARC_CX * SCALE,
        y_center * SCALE,
        hero_size * SCALE * 0.78,
        z_color,
    );

    // 3. Bold cue inside the lower arc mouth.
    let mid_y = ARC_CY + 40.0;
    if frame.stale {
        draw_text_centered(
            &mut img,
            copy.stale,
            ARC_CX * SCALE,
            mid_y * SCALE,
            18.0 * SCALE * 0.78,
            C_WARN,
        );
    } else if is_bad && frame.slope_ppm_per_h.map(|s| s <= -80.0) != Some(true) {
        fill_rect(
            &mut img,
            (62.0 * SCALE) as i32,
            ((mid_y - 16.0) * SCALE) as i32,
            (178.0 * SCALE) as i32,
            ((mid_y + 16.0) * SCALE) as i32,
            C_BAD,
        );
        draw_text_centered(
            &mut img,
            copy.window,
            ARC_CX * SCALE,
            mid_y * SCALE,
            21.0 * SCALE * 0.78,
            BG,
        );
    } else if moving_slope {
        if let Some(slope) = frame.slope_ppm_per_h {
            let up = slope > 0.0;
            let val = py_round_int(slope.abs() / 10.0) * 10;
            let col = if up {
                if slope >= 200.0 {
                    C_BAD
                } else {
                    C_WARN
                }
            } else {
                C_GOOD
            };
            let mut txt = format!("{}{}", if up { "+" } else { "−" }, val);
            if !up {
                if let Some(co2_val) = co2 {
                    if co2_val >= cfg.co2_ok_max as f64 {
                        let target = if is_bad {
                            cfg.co2_bad as f64
                        } else {
                            cfg.co2_ok_max as f64
                        };
                        if let Some(mins) = round_eta((co2_val - target) / (-slope) * 60.0) {
                            txt = format!("~{}{}", mins, copy.min_unit);
                        }
                    }
                }
            }
            let scale = 22.0 * SCALE * 0.78 / 7.0;
            let (tw, _) = text_size(&txt, scale);
            let tw_norm = tw / SCALE;
            let gap = 20.0;
            let ax = (W as f32 - (tw_norm + gap)) * 0.5;
            if is_bad {
                // Green outlined pill when actively ventilating out of BAD.
                let px0 = (ax - 14.0).max(46.0);
                let px1 = (W as f32 - px0).min(W as f32 - 46.0);
                let x0 = (px0 * SCALE) as i32;
                let x1 = (px1 * SCALE) as i32;
                let y0 = ((mid_y - 16.0) * SCALE) as i32;
                let y1 = ((mid_y + 16.0) * SCALE) as i32;
                let w_px = (2.4 * SCALE) as i32;
                fill_rect(&mut img, x0, y0, x1, y0 + w_px, C_GOOD);
                fill_rect(&mut img, x0, y1 - w_px, x1, y1, C_GOOD);
                fill_rect(&mut img, x0, y0, x0 + w_px, y1, C_GOOD);
                fill_rect(&mut img, x1 - w_px, y0, x1, y1, C_GOOD);
            }
            draw_big_arrow(
                &mut img,
                ax + 6.5,
                mid_y,
                if up { "up" } else { "down" },
                col,
                7.5,
            );
            draw_text_centered(
                &mut img,
                &txt,
                (ax + gap) * SCALE + tw / 2.0,
                mid_y * SCALE,
                22.0 * SCALE * 0.78,
                col,
            );
        }
    } else if legacy_trend {
        let t_col = if frame.trend == "up" { C_WARN } else { C_GOOD };
        draw_big_arrow(&mut img, ARC_CX, mid_y, frame.trend, t_col, 8.5);
    }

    // 4. Dotted cyber divider.
    draw_dotted_divider(&mut img, 178.0);

    // 5. Huge bottom temperature & humidity, colored by comfort thresholds.
    let (t_str, temp_col) = match frame.temp {
        None => ("--.-°".to_string(), C_DIM),
        Some(temp) => {
            let col = if temp > cfg.temp_day_max {
                C_HOT
            } else if temp < cfg.temp_day_min {
                C_COOL
            } else {
                C_HI
            };
            (format!("{temp:.1}°"), col)
        }
    };
    let (h_str, rh_col) = match frame.rh {
        None => ("--%".to_string(), C_DIM),
        Some(rh) => {
            let col = if rh < cfg.rh_alert_low {
                C_DRY
            } else if rh < cfg.rh_min {
                C_WARN
            } else if rh > cfg.rh_max {
                C_COOL
            } else {
                C_HI
            };
            (format!("{}%", py_int(rh)), col)
        }
    };
    let bottom_scale = 32.0 * SCALE * 0.62 / 7.0;
    draw_text(
        &mut img,
        &t_str,
        16.0 * SCALE,
        190.0 * SCALE,
        bottom_scale,
        temp_col,
    );
    let (hw, _) = text_size(&h_str, bottom_scale);
    draw_text(
        &mut img,
        &h_str,
        (W as f32 - 16.0) * SCALE - hw,
        190.0 * SCALE,
        bottom_scale,
        rh_col,
    );

    encode_jpeg(&img)
}

/// A frame saying there is no current reading — matching the Reactor LED arc.
pub fn render_status_frame(label: &str, since: Option<&str>, lang: &str) -> Vec<u8> {
    match try_render_status_frame(label, since, lang) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::error!("HelloCubic status frame render failed: {err}");
            Vec::new()
        }
    }
}

/// Fallible variant of [`render_status_frame`] used by the uploader.
pub fn try_render_status_frame(
    label: &str,
    since: Option<&str>,
    lang: &str,
) -> Result<Vec<u8>, String> {
    let copy = copy_for(lang);
    let mut img = RgbImage::from_pixel(
        (W as f32 * SCALE) as u32,
        (H as f32 * SCALE) as u32,
        Rgb(BG),
    );
    draw_led_arc(&mut img, None, &DEFAULT_SETTINGS, false, true);

    let localized = match label {
        "OFFLINE" => copy.offline.to_string(),
        "NO DATA" => copy.no_data.to_string(),
        other => other.to_string(),
    };
    draw_text_centered(
        &mut img,
        &localized,
        ARC_CX * SCALE,
        (ARC_CY + 4.0) * SCALE,
        22.0 * SCALE * 0.78,
        C_WARN,
    );
    draw_dotted_divider(&mut img, 178.0);
    if let Some(since) = since {
        if !since.is_empty() {
            draw_text_centered(
                &mut img,
                since,
                ARC_CX * SCALE,
                194.0 * SCALE + 11.0 * SCALE * 0.78,
                22.0 * SCALE * 0.78,
                C_MID,
            );
        }
    }
    encode_jpeg(&img)
}

static DEFAULT_SETTINGS: LazyLock<EnvSettings> = LazyLock::new(EnvSettings::default);

/// Inputs of an air frame (keyword-argument equivalent of Python's
/// `render_air_frame`).
#[derive(Debug, Clone)]
pub struct AirFrame<'a> {
    pub co2: Option<f64>,
    pub temp: Option<f64>,
    pub rh: Option<f64>,
    pub trend: &'a str,
    pub co2_zone: &'a str,
    pub stale: bool,
    pub slope_ppm_per_h: Option<f64>,
    pub lang: &'a str,
    pub settings: Option<&'a EnvSettings>,
}

impl<'a> AirFrame<'a> {
    pub fn new(
        co2: Option<f64>,
        temp: Option<f64>,
        rh: Option<f64>,
        trend: &'a str,
        co2_zone: &'a str,
    ) -> Self {
        Self {
            co2,
            temp,
            rh,
            trend,
            co2_zone,
            stale: false,
            slope_ppm_per_h: None,
            lang: "en",
            settings: None,
        }
    }

    pub fn stale(mut self, stale: bool) -> Self {
        self.stale = stale;
        self
    }

    pub fn slope(mut self, slope: Option<f64>) -> Self {
        self.slope_ppm_per_h = slope;
        self
    }

    pub fn lang(mut self, lang: &'a str) -> Self {
        self.lang = lang;
        self
    }

    pub fn settings(mut self, settings: Option<&'a EnvSettings>) -> Self {
        self.settings = settings;
        self
    }

    pub fn state_sig(&self) -> String {
        build_state_sig(
            self.co2,
            self.temp,
            self.rh,
            self.trend,
            self.co2_zone,
            self.stale,
            self.slope_ppm_per_h,
            self.lang,
            self.settings,
        )
    }
}

// ── Uploading ─────────────────────────────────────────────────────────────────

/// Frame upload seam: production uses the HelloCubic HTTP helper in
/// `vitals-integrations`; tests inject a recorder.
#[async_trait]
pub trait FrameUploader: Send + Sync {
    async fn upload(&self, base_url: &str, filename: &str, jpeg: &[u8]) -> Result<(), String>;
}

pub struct HttpUploader;

#[async_trait]
impl FrameUploader for HttpUploader {
    async fn upload(&self, base_url: &str, filename: &str, jpeg: &[u8]) -> Result<(), String> {
        vitals_integrations::cubic::upload_and_set(
            base_url,
            filename,
            jpeg,
            Duration::from_secs(vitals_integrations::cubic::DEFAULT_TIMEOUT_SECONDS),
        )
        .await
        .map_err(|err| err.to_string())
    }
}

#[derive(Clone)]
struct OwnedAirFrame {
    co2: Option<f64>,
    temp: Option<f64>,
    rh: Option<f64>,
    trend: String,
    co2_zone: String,
    stale: bool,
    slope_ppm_per_h: Option<f64>,
    lang: String,
    settings: Option<EnvSettings>,
}

impl OwnedAirFrame {
    fn from_frame(frame: &AirFrame<'_>) -> Self {
        Self {
            co2: frame.co2,
            temp: frame.temp,
            rh: frame.rh,
            trend: frame.trend.to_string(),
            co2_zone: frame.co2_zone.to_string(),
            stale: frame.stale,
            slope_ppm_per_h: frame.slope_ppm_per_h,
            lang: frame.lang.to_string(),
            settings: frame.settings.cloned(),
        }
    }

    fn render(self) -> Result<Vec<u8>, String> {
        let frame = AirFrame {
            co2: self.co2,
            temp: self.temp,
            rh: self.rh,
            trend: &self.trend,
            co2_zone: &self.co2_zone,
            stale: self.stale,
            slope_ppm_per_h: self.slope_ppm_per_h,
            lang: &self.lang,
            settings: self.settings.as_ref(),
        };
        try_render_air_frame(&frame)
    }
}

/// Upload a frame unless the display already shows this state, alternating the
/// two buffers so the switch never flickers.
async fn push_frame_with(
    uploader: &dyn FrameUploader,
    cubic_url: &str,
    state_sig: &str,
    render: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
    redis: Option<&RedisHandle>,
) -> bool {
    let mut current_buffer = "a";
    if let Some(redis) = redis {
        if redis.get(CUBIC_LAST_STATE_KEY).await.as_deref() == Some(state_sig) {
            return true;
        }
        if let Some(prev_buf) = redis.get(CUBIC_BUFFER_KEY).await {
            if !prev_buf.is_empty() {
                current_buffer = if prev_buf == "a" { "b" } else { "a" };
            }
        }
        note_change("state cache", "ok", "");
    }

    let next_filename = format!("vitals-air-{current_buffer}.jpg");
    let jpeg_bytes = match tokio::task::spawn_blocking(render).await {
        Ok(Ok(bytes)) if !bytes.is_empty() => bytes,
        Ok(Ok(_)) => {
            note_change("display", "render failed", "empty jpeg buffer");
            return false;
        }
        Ok(Err(err)) => {
            note_change("display", "render failed", &err);
            return false;
        }
        Err(err) => {
            note_change("display", "render failed", &err.to_string());
            return false;
        }
    };

    if let Err(err) = uploader
        .upload(cubic_url, &next_filename, &jpeg_bytes)
        .await
    {
        note_change("display", "update failed", &err);
        return false;
    }
    note_change("display", "ok", "");

    if let Some(redis) = redis {
        let ok1 = redis
            .set_ex(CUBIC_LAST_STATE_KEY, state_sig, CUBIC_STATE_TTL)
            .await;
        let ok2 = redis
            .set_ex(CUBIC_BUFFER_KEY, current_buffer, CUBIC_STATE_TTL)
            .await;
        if !ok1 || !ok2 {
            note_change("state cache", "unavailable", "");
        }
    }
    true
}

/// Push an air frame to HelloCubic with double buffering and flash-wear
/// deduplication.
pub async fn push_to_cubic(
    cubic_url: &str,
    frame: &AirFrame<'_>,
    redis: Option<&RedisHandle>,
) -> bool {
    push_to_cubic_with(&HttpUploader, cubic_url, frame, redis).await
}

/// [`push_to_cubic`] with an injected uploader (tests).
pub async fn push_to_cubic_with(
    uploader: &dyn FrameUploader,
    cubic_url: &str,
    frame: &AirFrame<'_>,
    redis: Option<&RedisHandle>,
) -> bool {
    if cubic_url.is_empty() {
        return false;
    }
    let state_sig = frame.state_sig();
    let owned = OwnedAirFrame::from_frame(frame);
    push_frame_with(
        uploader,
        cubic_url,
        &state_sig,
        move || owned.render(),
        redis,
    )
    .await
}

/// Replace whatever the display shows with a no-reading frame. Deduped like a
/// reading, so a night offline costs one flash write, not one per tick.
pub async fn push_status_to_cubic(
    cubic_url: &str,
    label: &str,
    since: Option<&str>,
    redis: Option<&RedisHandle>,
    lang: &str,
) -> bool {
    push_status_to_cubic_with(&HttpUploader, cubic_url, label, since, redis, lang).await
}

pub async fn push_status_to_cubic_with(
    uploader: &dyn FrameUploader,
    cubic_url: &str,
    label: &str,
    since: Option<&str>,
    redis: Option<&RedisHandle>,
    lang: &str,
) -> bool {
    if cubic_url.is_empty() {
        return false;
    }
    let sig = status_sig(label, since, lang);
    let label = label.to_string();
    let since = since.map(str::to_string);
    let lang = lang.to_string();
    push_frame_with(
        uploader,
        cubic_url,
        &sig,
        move || try_render_status_frame(&label, since.as_deref(), &lang),
        redis,
    )
    .await
}

async fn cubic_job_impl(
    conn: &mut vitals_core::db::Conn,
    redis: Option<&RedisHandle>,
    uploader: &dyn FrameUploader,
    cubic_url: &str,
    station_id: Option<&str>,
    now: Option<Timestamp>,
) -> CoreResult<()> {
    if cubic_url.is_empty() {
        return Ok(());
    }
    let enabled = modules_service::get_enabled_modules(conn, redis).await;
    if !enabled
        .get(env_settings::MODULE_KEY)
        .copied()
        .unwrap_or(false)
    {
        return Ok(());
    }

    let live_state = live::get_live(conn, redis, now, station_id).await?;
    let lang = language_service::get_language(conn, redis).await;
    let cfg = env_settings::get_settings(conn).await;

    let status = live_state
        .as_ref()
        .map(|state| state.station.status.clone())
        .unwrap_or_else(|| STATUS_NEVER.to_string());
    note_change(
        "station",
        if status == STATUS_ONLINE {
            "ok"
        } else {
            &status
        },
        "",
    );

    // Offline (or never heard from): the last reading is not the room any more.
    if live_state.is_none() || (status != STATUS_ONLINE && status != STATUS_STALE) {
        let since = live_state
            .as_ref()
            .and_then(|state| state.station.last_seen_at)
            .and_then(|dt| to_local_naive(Some(dt)))
            .map(|local| {
                format!(
                    "{:02}.{:02} {:02}:{:02}",
                    local.day(),
                    local.month(),
                    local.hour(),
                    local.minute()
                )
            });
        let label = if status == STATUS_NEVER {
            "NO DATA"
        } else {
            "OFFLINE"
        };
        push_status_to_cubic_with(uploader, cubic_url, label, since.as_deref(), redis, &lang).await;
        return Ok(());
    }

    let state = live_state.unwrap_or_default();
    let now_reading = state.now;
    let trend = match now_reading.co2_trend_ppm_per_h {
        Some(v) if v > 150.0 => "up",
        Some(v) if v < -150.0 => "down",
        _ => "flat",
    };
    let frame = AirFrame {
        co2: now_reading.co2_ppm.map(|v| v as f64),
        temp: now_reading.temperature_c,
        rh: now_reading.humidity_pct,
        trend,
        co2_zone: &now_reading.co2_zone,
        stale: status == STATUS_STALE,
        slope_ppm_per_h: now_reading.co2_trend_ppm_per_h,
        lang: &lang,
        settings: Some(&cfg),
    };
    push_to_cubic_with(uploader, cubic_url, &frame, redis).await;
    Ok(())
}

/// Scheduled task: refresh HelloCubic screen if configured and module is
/// enabled.
pub async fn environment_cubic_job(state: &AppState) -> CoreResult<()> {
    let cubic_url = config::cubic_url();
    if cubic_url.is_empty() {
        return Ok(());
    }
    let station_id = config::station_id();
    let mut conn = state.db.acquire().await?;
    cubic_job_impl(
        &mut conn,
        Some(&state.redis),
        &HttpUploader,
        &cubic_url,
        Some(&station_id),
        Some(now_utc()),
    )
    .await
}

/// Logic-level job entry (no commit needed) with an injected uploader.
pub async fn cubic_job_with(
    conn: &mut vitals_core::db::Conn,
    redis: Option<&RedisHandle>,
    uploader: &dyn FrameUploader,
    cubic_url: &str,
    station_id: Option<&str>,
    now: Option<Timestamp>,
) -> CoreResult<()> {
    cubic_job_impl(conn, redis, uploader, cubic_url, station_id, now).await
}

/// Helper used by tests / diagnostics to inspect the cached buffer keys.
pub async fn cached_cubic_state(redis: &RedisHandle) -> (Option<String>, Option<String>) {
    (
        redis.get(CUBIC_LAST_STATE_KEY).await,
        redis.get(CUBIC_BUFFER_KEY).await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_copy_glyphs_are_defined_for_ru_and_en() {
        for table in [&COPY_RU, &COPY_EN] {
            for text in [
                table.window,
                table.min_unit,
                table.stale,
                table.offline,
                table.no_data,
            ] {
                for ch in text.chars() {
                    assert_ne!(
                        glyph(ch),
                        FALLBACK_GLYPH,
                        "missing bitmap glyph for {ch:?} in {text:?}"
                    );
                }
            }
        }
    }
}
