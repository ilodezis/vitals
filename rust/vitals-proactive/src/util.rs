//! Small shared helpers for the proactive services.

use serde_json::Value;

/// Truthiness check for loosely typed JSON values.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Round to `digits` decimal places using half-even rounding without string
/// allocation.
pub fn round_to(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10_f64.powi(digits.min(12) as i32);
    let rounded = (value * factor).round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

pub fn round1(value: f64) -> f64 {
    round_to(value, 1)
}

pub fn round2(value: f64) -> f64 {
    round_to(value, 2)
}

pub fn round3(value: f64) -> f64 {
    round_to(value, 3)
}

/// Compact `g`-style formatting (up to 6 significant digits).
pub fn py_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let abs = value.abs();
    let sci = format!("{abs:.5e}");
    let Some((mantissa, exp_str)) = sci.split_once('e') else {
        return format!("{value}");
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let trimmed = digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };
    if !(-4..6).contains(&exp) {
        let mut m = digits.to_string();
        if m.len() > 1 {
            m.insert(1, '.');
        }
        let exp_sign = if exp < 0 { "-" } else { "+" };
        return format!("{sign}{m}e{exp_sign}{:02}", exp.abs());
    }
    let mut out = String::new();
    if exp >= 0 {
        let pos = (exp + 1) as usize;
        if pos >= digits.len() {
            out.push_str(digits);
            out.push_str(&"0".repeat(pos - digits.len()));
        } else {
            out.push_str(&digits[..pos]);
            out.push('.');
            out.push_str(&digits[pos..]);
        }
    } else {
        out.push_str("0.");
        out.push_str(&"0".repeat((-exp - 1) as usize));
        out.push_str(digits);
    }
    format!("{sign}{out}")
}

/// Scalar JSON value rendered as a short string (returns empty string for null).
pub fn scalar_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                n.to_string()
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Message identifier string extracted from a numeric or string JSON scalar.
pub fn id_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `Option<f64>` mean rounded to one decimal.
pub fn mean_opt<I: IntoIterator<Item = f64>>(values: I) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0usize;
    for value in values {
        sum += value;
        count += 1;
    }
    if count == 0 {
        None
    } else {
        Some(round1(sum / count as f64))
    }
}

/// Parse a finite `f64` from a JSON number or numeric string (booleans rejected).
pub fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}
