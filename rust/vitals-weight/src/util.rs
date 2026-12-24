//! Small numeric / JSON formatting helpers shared by the weight services.

use jiff::civil::Date;
use serde_json::Value;

/// Round to a fixed number of decimals using round-half-even.
pub(crate) fn round_to(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10_f64.powi(decimals.min(15) as i32);
    let rounded = (value * factor).round_ties_even() / factor;
    if rounded == 0.0 || !rounded.is_finite() {
        if rounded == 0.0 {
            0.0
        } else {
            value
        }
    } else {
        rounded
    }
}

/// Python `format(value, "g")` (six significant digits, trailing zeros
/// trimmed, scientific notation outside -4..6).
pub(crate) fn format_g(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        if !value.is_finite() {
            return format!("{value}");
        }
        return "0".to_string();
    }
    let exp = value.abs().log10().floor() as i32;
    if !(-4..6).contains(&exp) {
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

pub(crate) fn date_str(d: Date) -> String {
    d.to_string()
}

/// Parse the first ten characters as an ISO date without byte-boundary panics
/// on arbitrary user/LLM strings.
pub(crate) fn parse_date_safe(raw: &str) -> Option<Date> {
    let trimmed = raw.trim();
    let prefix: String = trimmed.chars().take(10).collect();
    if prefix.chars().count() != 10 {
        return None;
    }
    Date::strptime("%Y-%m-%d", &prefix).ok()
}

pub(crate) fn opt_date_str(d: Option<Date>) -> Option<String> {
    d.map(date_str)
}

/// Parse a numeric value from JSON, rejecting non-finite numbers (`NaN`, `±Inf`).
pub(crate) fn value_as_f64(v: Option<&Value>) -> Option<f64> {
    let parsed = match v? {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            if s.is_empty() {
                None
            } else {
                s.trim().parse::<f64>().ok()
            }
        }
        _ => None,
    };
    parsed.filter(|x| x.is_finite())
}

/// JSON number for a float, or `Value::Null` when non-finite.
pub(crate) fn json_f64(v: f64) -> Value {
    match serde_json::Number::from_f64(v) {
        Some(n) => Value::Number(n),
        None => Value::Null,
    }
}

/// Render a message template with Python-style `{name:g}` / `{name}` formatting.
/// Core `i18n::t_lang` currently only substitutes `{name}`, so `:g` specs are
/// handled here while keeping the catalog text in core i18n.
pub(crate) fn format_message_g(
    lang: &str,
    key: &str,
    values: &[(&str, f64)],
    strings: &[(&str, &str)],
) -> String {
    let mut text = vitals_core::i18n::t_lang(lang, key, &[]);
    for (name, val) in strings {
        text = text.replace(&format!("{{{name}}}"), val);
    }
    for (name, val) in values {
        let g = format_g(*val);
        text = text.replace(&format!("{{{name}:g}}"), &g);
        text = text.replace(&format!("{{{name}}}"), &g);
    }
    text
}
