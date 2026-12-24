//! Strength-progression engine (pure, no DB), ported from
//! `vitals/services/analytics/progression.py`.

use jiff::civil::Date;

pub const DOUBLE_PROGRESSION: &str = "double_progression";
pub const LINEAR: &str = "linear";

pub const ADVANCE: &str = "advance";
pub const HOLD: &str = "hold";
pub const DELOAD: &str = "deload";

fn signal(status: &str) -> &'static str {
    match status {
        ADVANCE => "🟢",
        HOLD => "🟡",
        DELOAD => "🔴",
        _ => "",
    }
}

const PLATE_STEP: f64 = 2.5;

#[derive(Debug, Clone)]
pub struct ProgressionConfig {
    pub scheme: String,
    pub rep_min: i32,
    pub rep_max: i32,
    pub increment_kg: f64,
    pub deload_factor: f64,
    pub stop_after_failures: i32,
}

impl Default for ProgressionConfig {
    fn default() -> Self {
        Self {
            scheme: DOUBLE_PROGRESSION.to_string(),
            rep_min: 8,
            rep_max: 12,
            increment_kg: 2.5,
            deload_factor: 0.9,
            stop_after_failures: 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionResult {
    pub on_date: Date,
    pub weight_kg: f64,
    pub reps: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressionVerdict {
    pub status: String,
    pub signal: String,
    pub message: String,
    pub suggested_weight_kg: Option<f64>,
    pub current_weight_kg: Option<f64>,
}

/// Format a float like Python's `f"{value:g}"` for the values progression
/// messages use.
pub(crate) fn format_g(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        if !value.is_finite() {
            return format!("{value}");
        }
        return "0".to_string();
    }
    let exp = value.abs().log10().floor() as i32;
    if !(-4..6).contains(&exp) {
        // Six significant digits in scientific notation, trimmed.
        let mut s = format!("{:.5e}", value);
        if let Some((mantissa, exponent)) = s.split_once('e') {
            let mut mant = mantissa
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string();
            if mant.is_empty() {
                mant = "0".to_string();
            }
            let e: i32 = exponent.parse().unwrap_or(0);
            let sign = if e < 0 { "-" } else { "+" };
            s = format!("{mant}e{sign}{:02}", e.abs());
        }
        return s;
    }
    let decimals = (5 - exp).max(0) as usize;
    let s = format!("{:.*}", decimals, value);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

fn round_to_plate(weight: f64) -> f64 {
    (weight / PLATE_STEP).round_ties_even() * PLATE_STEP
}

fn failure_streak(sessions: &[&SessionResult], rep_min: i32) -> i32 {
    let mut streak = 0;
    for s in sessions.iter().rev() {
        let worst = s.reps.iter().copied().min().unwrap_or(0);
        if worst < rep_min {
            streak += 1;
        } else {
            break;
        }
    }
    streak
}

/// Decide the next move for an exercise from its session history
/// (chronological, oldest -> newest). Returns `None` when there's no history.
pub fn evaluate_progression(
    sessions: &[SessionResult],
    config: &ProgressionConfig,
) -> Option<ProgressionVerdict> {
    let sessions: Vec<&SessionResult> = sessions.iter().filter(|s| !s.reps.is_empty()).collect();
    if sessions.is_empty() {
        return None;
    }
    let latest = *sessions.last()?;
    let current = latest.weight_kg;

    let streak = failure_streak(&sessions, config.rep_min);
    if streak >= config.stop_after_failures {
        let suggested = round_to_plate(current * config.deload_factor);
        let pct = ((1.0 - config.deload_factor) * 100.0).round() as i64;
        return Some(ProgressionVerdict {
            status: DELOAD.to_string(),
            signal: signal(DELOAD).to_string(),
            message: format!(
                "{streak} сессии подряд ниже {} повт. — снизить вес ~{pct}% до {} кг.",
                config.rep_min,
                format_g(suggested)
            ),
            suggested_weight_kg: Some(suggested),
            current_weight_kg: Some(current),
        });
    }

    let worst = latest.reps.iter().copied().min().unwrap_or(0);

    if config.scheme == LINEAR {
        if worst >= config.rep_min {
            let suggested = round_to_plate(current + config.increment_kg);
            return Some(ProgressionVerdict {
                status: ADVANCE.to_string(),
                signal: signal(ADVANCE).to_string(),
                message: format!(
                    "Цель {} повт. взята — +{} кг до {} кг.",
                    config.rep_min,
                    format_g(config.increment_kg),
                    format_g(suggested)
                ),
                suggested_weight_kg: Some(suggested),
                current_weight_kg: Some(current),
            });
        }
        return Some(ProgressionVerdict {
            status: HOLD.to_string(),
            signal: signal(HOLD).to_string(),
            message: format!(
                "Держим {} кг до {} повт. во всех сетах.",
                format_g(current),
                config.rep_min
            ),
            suggested_weight_kg: Some(current),
            current_weight_kg: Some(current),
        });
    }

    // double_progression
    if worst >= config.rep_max {
        let suggested = round_to_plate(current + config.increment_kg);
        return Some(ProgressionVerdict {
            status: ADVANCE.to_string(),
            signal: signal(ADVANCE).to_string(),
            message: format!(
                "Верх диапазона ({} повт.) взят во всех сетах — +{} кг до {} кг.",
                config.rep_max,
                format_g(config.increment_kg),
                format_g(suggested)
            ),
            suggested_weight_kg: Some(suggested),
            current_weight_kg: Some(current),
        });
    }
    Some(ProgressionVerdict {
        status: HOLD.to_string(),
        signal: signal(HOLD).to_string(),
        message: format!(
            "Добираем повторы к {} на {} кг (сейчас минимум {}).",
            config.rep_max,
            format_g(current),
            worst
        ),
        suggested_weight_kg: Some(current),
        current_weight_kg: Some(current),
    })
}
