//! Small shared helpers for the therapy services: Python-compatible numeric
//! formatting/rounding, lenient JSON-to-int parsing, i18n template formatting
//! and language preference lookup.

use serde_json::Value;
use vitals_core::db::Conn;

/// Round to `decimals` places using round-half-even.
pub fn round_to(value: f64, decimals: usize) -> f64 {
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

/// Format a float like Python's `f"{value:g}"` (6 significant digits, trailing
/// zeros removed, scientific notation outside [1e-4, 1e6)).
pub fn py_format_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    let neg = value.is_sign_negative();
    let x = value.abs();
    if x == 0.0 {
        return if neg {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    let sci = format!("{:.5e}", x);
    let Some((mant, exp_str)) = sci.split_once('e') else {
        return value.to_string();
    };
    let Ok(exp) = exp_str.parse::<i32>() else {
        return value.to_string();
    };
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let body = if !(-4..6).contains(&exp) {
        let trimmed = digits.trim_end_matches('0');
        let mant_out = if trimmed.len() <= 1 {
            trimmed.to_string()
        } else {
            format!("{}.{}", &trimmed[..1], &trimmed[1..])
        };
        let exp_sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", mant_out, exp_sign, exp.abs())
    } else {
        let mut s = String::new();
        if exp >= 0 {
            let int_len = (exp + 1) as usize;
            if digits.len() <= int_len {
                s.push_str(&digits);
                while s.len() < int_len {
                    s.push('0');
                }
            } else {
                s.push_str(&digits[..int_len]);
                s.push('.');
                s.push_str(&digits[int_len..]);
            }
        } else {
            s.push_str("0.");
            for _ in 0..(-exp - 1) {
                s.push('0');
            }
            s.push_str(&digits);
        }
        if s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        s
    };
    if neg {
        format!("-{}", body)
    } else {
        body
    }
}

/// Python `repr()` for a string value (enough for error messages).
pub fn py_repr_str(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("'{}'", escaped)
}

/// Python `str()` applied to a JSON value.
pub fn py_str_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Python `int(value)` for JSON scalars (floats truncate toward zero, strings
/// must be integer-ish).
pub fn parse_py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                let f = n.as_f64()?;
                if f.is_finite() {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Python truthiness for JSON values (`bool(value)`).
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Coerce a JSON value with Python `float()` semantics, rejecting non-finite
/// values (`NaN`, `±Inf`).
pub fn parse_py_float(value: &Value) -> Option<f64> {
    let parsed = match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed.filter(|x| x.is_finite())
}

fn first_nonempty<'a>(values: &[Option<&'a str>]) -> Option<&'a str> {
    values.iter().flatten().copied().find(|s| !s.is_empty())
}

pub fn pick_nonempty<'a>(values: &[Option<&'a str>]) -> Option<&'a str> {
    first_nonempty(values)
}

/// Apply Python-style `str.format` placeholders (`{name}`, `{name:g}`,
/// `{name:+.2f}`) to an already-looked-up translation template.
pub fn format_message_template(template: &str, kwargs: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '{' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                out.push('{');
                i += 2;
                continue;
            }
            if let Some(rel_end) = chars[i + 1..].iter().position(|c| *c == '}') {
                let end = i + 1 + rel_end;
                let inner: String = chars[i + 1..end].iter().collect();
                let (name, spec) = match inner.split_once(':') {
                    Some((n, s)) => (n, Some(s)),
                    None => (inner.as_str(), None),
                };
                if let Some((_, value)) = kwargs.iter().find(|(k, _)| *k == name) {
                    let formatted = match spec {
                        None => value.clone(),
                        Some("g") => match value.trim().parse::<f64>() {
                            Ok(v) => py_format_g(v),
                            Err(_) => value.clone(),
                        },
                        Some(s) if s.ends_with('f') => {
                            let body = s.trim_end_matches('f');
                            let plus = body.starts_with('+');
                            let precision = match body.split_once('.') {
                                Some((_, frac)) => frac.parse::<usize>().unwrap_or(6),
                                None => 6,
                            };
                            match value.trim().parse::<f64>() {
                                Ok(v) if v.is_finite() => {
                                    let res = format!("{:.*}", precision, v);
                                    if plus && !res.starts_with('-') {
                                        format!("+{}", res)
                                    } else {
                                        res
                                    }
                                }
                                _ => value.clone(),
                            }
                        }
                        Some(_) => value.clone(),
                    };
                    out.push_str(&formatted);
                } else {
                    out.push('{');
                    out.push_str(&inner);
                    out.push('}');
                }
                i = end + 1;
                continue;
            }
        } else if ch == '}' && i + 1 < chars.len() && chars[i + 1] == '}' {
            out.push('}');
            i += 2;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Look up a key in the current thread language and apply Python-style
/// formatting. Needed for keys whose message uses format specs (`:g`, `:+.2f`)
/// that the core i18n substitution does not expand.
pub fn t_fmt(key: &str, kwargs: &[(&str, String)]) -> String {
    let lang = vitals_core::i18n::current_lang();
    let template = vitals_core::i18n::t_lang(&lang, key, &[]);
    format_message_template(&template, kwargs)
}

/// Set the thread-local language from the UI preference and return it.
pub async fn apply_ui_language(conn: &mut Conn) -> String {
    vitals_settings::language_service::get_language(conn, None).await
}
