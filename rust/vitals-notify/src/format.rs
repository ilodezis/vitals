//! Number formatting helpers matching Python's `f"{x:g}"` / `round` semantics
//! where messages and guard reasons depend on them.

use serde_json::Value;

/// Python `f"{value:g}"` for finite and non-finite floats (6 significant digits,
/// trailing zeros stripped, exponent form outside `[-4, 6)`).
pub(crate) fn py_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }

    let sci = format!("{value:.5e}");
    let Some((mantissa, exp_str)) = sci.split_once('e') else {
        return trim_zeros(&sci);
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    if !(-4..6).contains(&exp) {
        let mantissa = trim_zeros(mantissa);
        let sign = if exp >= 0 { '+' } else { '-' };
        let abs = exp.abs();
        format!("{mantissa}e{sign}{abs:02}")
    } else {
        let decimals = (5 - exp).max(0) as usize;
        trim_zeros(&format!("{value:.decimals$}"))
    }
}

fn trim_zeros(text: &str) -> String {
    if !text.contains('.') {
        return text.to_string();
    }
    let mut out = text.trim_end_matches('0').to_string();
    if out.ends_with('.') {
        out.pop();
    }
    out
}

/// Parse a JSON value as a float the way Python's `float()` does for simple
/// scalars (numbers and numeric strings). Booleans/null/containers are `None`.
pub(crate) fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub(crate) fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
