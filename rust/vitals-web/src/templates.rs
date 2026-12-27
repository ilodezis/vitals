//! Server-rendered pages: login, 2FA, OAuth consent, 404 and the public doctor
//! report. Templates are embedded from `web/templates` at compile time and use
//! minijinja (Jinja2 syntax) with the same filters/globals as `web/templating.py`.

use minijinja::value::{Kwargs, Rest, Value as JValue};
use minijinja::{Environment, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use vitals_core::i18n;

const BASE: &str = include_str!("../../../web/templates/base.html");
const LOGIN: &str = include_str!("../../../web/templates/login.html");
const LOGIN_2FA: &str = include_str!("../../../web/templates/login_2fa.html");
const OAUTH: &str = include_str!("../../../web/templates/oauth_authorize.html");
const NOT_FOUND: &str = include_str!("../../../web/templates/404.html");
const LOGIN_STYLES: &str = include_str!("../../../web/templates/partials/login_styles.html");
const SHARE_NOTICE: &str = include_str!("../../../web/templates/share/_notice.html");
const SHARE_GONE: &str = include_str!("../../../web/templates/share/gone.html");
const SHARE_PASSWORD: &str = include_str!("../../../web/templates/share/password.html");
const SHARE_PUBLIC: &str = include_str!("../../../web/templates/share/public_report.html");

static STATIC_VERSIONS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

static ENV: OnceLock<Environment<'static>> = OnceLock::new();

fn as_f64(value: &Value) -> Option<f64> {
    f64::try_from(value.clone()).ok()
}

fn format_number(value: Value, decimals: Option<Value>) -> String {
    let fixed_decimals = decimals.and_then(|d| {
        if d.is_undefined() || d.is_none() {
            None
        } else {
            d.as_i64()
                .filter(|&x| (0..=6).contains(&x))
                .map(|x| x as usize)
        }
    });
    let n = if let Some(i) = value.as_i64() {
        if fixed_decimals.is_none_or(|d| d == 0) {
            return group_int(i);
        }
        i as f64
    } else if let Some(f) = as_f64(&value) {
        f
    } else if let Some(s) = value.as_str() {
        match s.trim().parse::<f64>() {
            Ok(f) => f,
            Err(_) => return s.to_string(),
        }
    } else {
        return value.to_string();
    };
    if n.is_nan() || n.is_infinite() {
        return value.to_string();
    }
    let dec = i18n::decimal(".").chars().next().unwrap_or('.');
    if let Some(d) = fixed_decimals {
        let s = format!("{:.*}", d, n);
        if d == 0 {
            let trimmed = s.trim_start_matches('-');
            let sign = if s.starts_with('-') && trimmed != "0" {
                "-"
            } else {
                ""
            };
            return format!("{}{}", sign, group_digits(trimmed));
        }
        if let Some(dot) = s.find('.') {
            let int_part = &s[..dot];
            let (sign, digits) = if let Some(rest) = int_part.strip_prefix('-') {
                ("-", rest)
            } else {
                ("", int_part)
            };
            return format!("{}{}{}{}", sign, group_digits(digits), dec, &s[dot + 1..]);
        }
        return s;
    }
    if (n - n.round()).abs() < 1e-9 {
        return group_int(n.round() as i64);
    }
    // Python's `round(n, 1)` is banker's rounding; Rust's float formatter uses
    // the same ties-to-even rule (unlike f64::round, which is half-away).
    let rounded = format!("{:.1}", n).parse::<f64>().unwrap_or(n);
    if (rounded - rounded.round()).abs() < 1e-9 {
        return group_int(rounded.round() as i64);
    }
    let s = format!("{:.1}", rounded);
    let mut parts = s.replace('.', &dec.to_string());
    if let Some(dot) = s.find('.') {
        let int_part: String = s[..dot].replace(',', "");
        let (sign, digits) = if let Some(rest) = int_part.strip_prefix('-') {
            ("-", rest)
        } else {
            ("", int_part.as_str())
        };
        parts = format!("{}{}{}{}", sign, group_digits(digits), dec, &s[dot + 1..]);
    }
    parts
}

fn group_digits(digits: &str) -> String {
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

fn group_int(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let grouped = group_digits(&digits);
    if neg {
        format!("-{grouped}")
    } else {
        grouped
    }
}

fn format_date(value: Value) -> String {
    let s = if let Some(s) = value.as_str() {
        s.trim().to_string()
    } else {
        let t = value.to_string();
        if t.is_empty() || t == "none" || t == "null" {
            return String::new();
        }
        t
    };
    if s.is_empty() {
        return String::new();
    }
    if let Some(lit) = s.get(..10) {
        let parts: Vec<&str> = lit.split(['-', '.']).collect();
        if parts.len() == 3 {
            if parts[0].len() == 4 {
                return format!("{}-{}-{}", parts[2], parts[1], parts[0]);
            }
            return format!("{}-{}-{}", parts[0], parts[1], parts[2]);
        }
    }
    s
}

fn plural_ru(n: Value, one: String, few: String, many: String) -> String {
    let n = n.as_i64().unwrap_or(0).abs();
    if n % 10 == 1 && n % 100 != 11 {
        one
    } else if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) {
        few
    } else {
        many
    }
}

fn days_word(n: Value) -> String {
    let count = as_f64(&n).unwrap_or(0.0);
    let lang = i18n::current_lang();
    i18n::plural(
        count,
        &i18n::t("common.day_one", &[]),
        &i18n::t("common.day_few", &[]),
        Some(&i18n::t("common.day_many", &[])),
        &lang,
    )
}

fn format_domain(value: Value) -> String {
    let s = value.to_string();
    i18n::t(&format!("share.section.{s}"), &[])
}

fn format_unit(value: Value) -> Value {
    let raw = match value.as_str() {
        Some(s) => s.to_string(),
        None => {
            if value.is_none() {
                String::new()
            } else {
                value.to_string()
            }
        }
    };
    let escaped = raw
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;");
    Value::from_safe_string(escaped.replace("10^9", "10<sup>9</sup>"))
}

fn format_filter_value(filter: &str, value: JValue) -> String {
    // Python-style printf formatting for the `format` filter used in templates
    // ("%+.1f"). Falls back to plain display when the spec is unsupported.
    let v = if let Some(f) = as_f64(&value) {
        f
    } else if let Some(i) = value.as_i64() {
        i as f64
    } else if let Some(s) = value.as_str() {
        s.parse::<f64>().unwrap_or(0.0)
    } else {
        0.0
    };
    let spec = filter.trim();
    let plus = spec.contains('+');
    let prec = spec.rsplit('.').next().and_then(|s| {
        s.trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse::<usize>()
            .ok()
    });
    let sign = if plus && v >= 0.0 { "+" } else { "" };
    match prec {
        Some(1) => format!("{}{:.1}", sign, v),
        Some(2) => format!("{}{:.2}", sign, v),
        Some(0) => format!("{}{:.0}", sign, v),
        _ => format!("{}{}", sign, v),
    }
}

fn static_version(path: String) -> String {
    let cache = STATIC_VERSIONS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(&path) {
            return cached.clone();
        }
    }
    let dir = vitals_media::static_dir_from_env();
    let versioned = path
        .strip_prefix("/static/")
        .and_then(|rel| std::fs::metadata(dir.join(rel)).ok())
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|dur| format!("{path}?v={}", dur.as_secs()))
        .unwrap_or_else(|| path.clone());
    if let Ok(mut guard) = cache.lock() {
        guard.insert(path, versioned.clone());
    }
    versioned
}

fn t_global(args: Rest<JValue>, kwargs: Kwargs) -> JValue {
    let key = args.first().map(|v| v.to_string()).unwrap_or_default();
    let mut pairs: Vec<(String, String)> = Vec::new();
    for k in kwargs.args() {
        let v: JValue = kwargs.peek(k).unwrap_or_default();
        let val = if let Some(s) = v.as_str() {
            s.to_string()
        } else if let Some(i) = v.as_i64() {
            i.to_string()
        } else if let Some(f) = as_f64(&v) {
            if (f - f.round()).abs() < 1e-9 {
                format!("{}", f.round() as i64)
            } else {
                format!("{f}")
            }
        } else {
            v.to_string()
        };
        pairs.push((k.to_string(), val));
    }
    let refs: Vec<(&str, String)> = pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    JValue::from(i18n::t(&key, &refs))
}

fn jscalar(value: &JValue) -> serde_json::Value {
    if value.is_none() || value.is_undefined() {
        serde_json::Value::Null
    } else if let Some(s) = value.as_str() {
        serde_json::Value::String(s.to_string())
    } else if let Some(i) = value.as_i64() {
        serde_json::Value::Number(i.into())
    } else if let Ok(f) = f64::try_from(value.clone()) {
        serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null)
    } else {
        serde_json::Value::String(value.to_string())
    }
}

fn jvalue_points(value: &JValue) -> Vec<serde_json::Value> {
    let Ok(iter) = value.try_iter() else {
        return Vec::new();
    };
    iter.map(|item| {
        let Ok(inner) = item.try_iter() else {
            return jscalar(&item);
        };
        serde_json::Value::Array(inner.map(|part| jscalar(&part)).collect())
    })
    .collect()
}

fn weight_svg_global(points: JValue, ma: JValue) -> Value {
    let raw = jvalue_points(&points);
    let avg = jvalue_points(&ma);
    let svg = vitals_platform::share_chart::weight_svg_opt(Some(&raw), Some(&avg), 680, 240);
    Value::from_safe_string(svg)
}

fn env() -> &'static Environment<'static> {
    ENV.get_or_init(|| {
        let mut env = Environment::new();
        env.add_template("base.html", BASE)
            .expect("base.html must compile");
        env.add_template("login.html", LOGIN)
            .expect("login.html must compile");
        env.add_template("login_2fa.html", LOGIN_2FA)
            .expect("login_2fa.html must compile");
        env.add_template("oauth_authorize.html", OAUTH)
            .expect("oauth_authorize.html must compile");
        env.add_template("404.html", NOT_FOUND)
            .expect("404.html must compile");
        env.add_template("partials/login_styles.html", LOGIN_STYLES)
            .expect("partials/login_styles.html must compile");
        env.add_template("share/_notice.html", SHARE_NOTICE)
            .expect("share/_notice.html must compile");
        env.add_template("share/gone.html", SHARE_GONE)
            .expect("share/gone.html must compile");
        env.add_template("share/password.html", SHARE_PASSWORD)
            .expect("share/password.html must compile");
        env.add_template("share/public_report.html", SHARE_PUBLIC)
            .expect("share/public_report.html must compile");
        env.add_filter("format_number", format_number);
        env.add_filter("format_date", format_date);
        env.add_filter("plural_ru", plural_ru);
        env.add_filter("days_word", days_word);
        env.add_filter("format_domain", format_domain);
        env.add_filter("format_unit", format_unit);
        env.add_filter("format", format_filter_value);
        env.add_function("static_version", static_version);
        env.add_function("t", t_global);
        env.add_function("weight_svg", weight_svg_global);
        env
    })
}

pub fn render(template: &str, ctx: Value) -> String {
    let env = env();
    match env.get_template(template) {
        Ok(tmpl) => tmpl.render(ctx).unwrap_or_else(|e| {
            tracing::error!("template {template} render failed: {e}");
            "<h1>Template error</h1>".to_string()
        }),
        Err(e) => {
            tracing::error!("template {template} missing: {e}");
            "<h1>Template not found</h1>".to_string()
        }
    }
}

/// Build the `request` context object templates expect.
pub fn request_ctx(lang: &str, path: &str) -> Value {
    minijinja::context! {
        state => minijinja::context! { lang => lang },
        url => minijinja::context! { path => path, query => "" },
    }
}

pub fn render_login(lang: &str, next: &str, passkeys: bool, error: Option<&str>) -> String {
    i18n::set_current_lang(lang);
    let ctx = minijinja::context! {
        request => request_ctx(lang, "/login"),
        next => next,
        passkeys => passkeys,
        error => error,
    };
    render("login.html", ctx)
}

pub fn render_login_2fa(lang: &str, next: &str, error: Option<&str>) -> String {
    i18n::set_current_lang(lang);
    let ctx = minijinja::context! {
        request => request_ctx(lang, "/login/2fa"),
        next => next,
        error => error,
    };
    render("login_2fa.html", ctx)
}

#[allow(clippy::too_many_arguments)]
pub fn render_oauth(
    lang: &str,
    error: Option<&str>,
    client_id: &str,
    redirect_uri: &str,
    redirect_domain: &str,
    state: &str,
    code_challenge: &str,
    code_challenge_method: &str,
) -> String {
    i18n::set_current_lang(lang);
    let ctx = minijinja::context! {
        request => request_ctx(lang, "/oauth/authorize"),
        error => error,
        client_id => client_id,
        redirect_uri => redirect_uri,
        redirect_domain => redirect_domain,
        state => state,
        code_challenge => code_challenge,
        code_challenge_method => code_challenge_method,
    };
    render("oauth_authorize.html", ctx)
}

pub fn render_404(lang: &str, requested_path: &str) -> String {
    i18n::set_current_lang(lang);
    let ctx = minijinja::context! {
        request => request_ctx(lang, requested_path),
        requested_path => requested_path,
    };
    render("404.html", ctx)
}

pub fn render_share_gone(lang: &str, path: &str) -> String {
    i18n::set_current_lang(lang);
    let ctx = minijinja::context! {
        request => request_ctx(lang, path),
    };
    render("share/gone.html", ctx)
}

pub fn render_share_password(lang: &str, path: &str, error: bool) -> String {
    i18n::set_current_lang(lang);
    let ctx = minijinja::context! {
        request => request_ctx(lang, path),
        error => error,
    };
    render("share/password.html", ctx)
}

pub fn render_public_report(
    lang: &str,
    path: &str,
    ctx: std::collections::BTreeMap<String, serde_json::Value>,
) -> String {
    i18n::set_current_lang(lang);
    let mut map: std::collections::BTreeMap<String, Value> = ctx
        .into_iter()
        .map(|(k, v)| (k, Value::from(minijinja::value::Serde(v))))
        .collect();
    map.insert("request".to_string(), request_ctx(lang, path));
    render("share/public_report.html", Value::from(map))
}
