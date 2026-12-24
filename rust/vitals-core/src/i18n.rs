//! i18n for Vitals (EN default, RU original). Dictionaries are generated from
//! `vitals/i18n.py` into `assets/i18n.json`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

static DICT: OnceLock<HashMap<String, HashMap<String, String>>> = OnceLock::new();

fn dict() -> &'static HashMap<String, HashMap<String, String>> {
    DICT.get_or_init(|| {
        serde_json::from_str(include_str!("assets/i18n.json")).unwrap_or_else(|e| {
            tracing::error!("embedded i18n.json failed to parse: {e}");
            HashMap::new()
        })
    })
}

tokio::task_local! {
    static TASK_LANG: RefCell<String>;
}

thread_local! {
    static CURRENT_LANG: RefCell<String> = const { RefCell::new(String::new()) };
}

fn thread_lang() -> String {
    CURRENT_LANG.with(|l| {
        let value = l.borrow();
        if value.is_empty() {
            "en".to_string()
        } else {
            value.clone()
        }
    })
}

pub fn current_lang() -> String {
    TASK_LANG
        .try_with(|l| l.borrow().clone())
        .unwrap_or_else(|_| thread_lang())
}

pub fn set_current_lang(lang: &str) {
    let updated_task = TASK_LANG
        .try_with(|l| {
            *l.borrow_mut() = lang.to_string();
        })
        .is_ok();
    if !updated_task {
        CURRENT_LANG.with(|l| *l.borrow_mut() = lang.to_string());
    }
}

/// Bind the UI language to the current Tokio task for the lifetime of `future`.
/// Requests and scheduled jobs run inside this scope so language survives
/// awaits and task migration across worker threads (Python's ContextVar).
pub async fn with_lang<F>(lang: String, future: F) -> F::Output
where
    F: std::future::Future,
{
    TASK_LANG.scope(RefCell::new(lang), future).await
}

pub fn set_lang(lang: &str) {
    set_current_lang(lang);
}

pub fn t(key: &str, kwargs: &[(&str, String)]) -> String {
    let lang = current_lang();
    t_lang(&lang, key, kwargs)
}

/// Translate a key for an explicit language without touching the thread-local
/// current language. Used by services whose API takes a language argument.
pub fn t_lang(lang: &str, key: &str, kwargs: &[(&str, String)]) -> String {
    let d = dict();
    let mut text = d
        .get(lang)
        .and_then(|m| m.get(key))
        .or_else(|| d.get("en").and_then(|m| m.get(key)))
        .cloned()
        .unwrap_or_else(|| key.to_string());
    if !kwargs.is_empty() {
        for (k, v) in kwargs {
            text = text.replace(&format!("{{{}}}", k), v);
        }
    }
    text
}

pub fn t_kw(key: &str, kwargs: &[(&str, String)]) -> String {
    t(key, kwargs)
}

#[macro_export]
macro_rules! tr {
    ($key:expr) => { $crate::i18n::t($key, &[]) };
    ($key:expr, $($k:ident = $v:expr),+ $(,)?) => {{
        let mut pairs: Vec<(&str, String)> = Vec::new();
        $( pairs.push((stringify!($k), ($v).to_string())); )+
        $crate::i18n::t($key, &pairs)
    }};
}

pub fn get_js_strings(lang: &str) -> HashMap<String, String> {
    let d = dict();
    let src = d.get(lang).or_else(|| d.get("en"));
    let mut out = HashMap::new();
    if let Some(m) = src {
        for (k, v) in m {
            if let Some(stripped) = k.strip_prefix("js.") {
                out.insert(stripped.to_string(), v.clone());
            } else {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

pub fn plural(n: f64, one: &str, few_or_other: &str, many: Option<&str>, lang: &str) -> String {
    let abs = n.abs();
    let is_fractional = abs.is_finite() && abs.fract() != 0.0;
    if is_fractional {
        return few_or_other.to_string();
    }
    let n = abs as i64;
    if lang == "ru" {
        if let Some(many) = many {
            if n % 10 == 1 && n % 100 != 11 {
                return one.to_string();
            }
            if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) {
                return few_or_other.to_string();
            }
            return many.to_string();
        }
    }
    if n == 1 {
        one.to_string()
    } else {
        few_or_other.to_string()
    }
}

pub fn decimal(text: &str) -> String {
    let lang = current_lang();
    let sep = dict()
        .get(&lang)
        .and_then(|m| m.get("common.decimal_sep"))
        .or_else(|| dict().get("en").and_then(|m| m.get("common.decimal_sep")))
        .cloned()
        .unwrap_or_else(|| ".".to_string());
    text.replace('.', &sep)
}

pub fn locale(lang: &str) -> &'static str {
    if lang == "ru" {
        "ru"
    } else {
        "en"
    }
}

pub fn ensure_loaded() -> usize {
    dict().get("en").map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_language_scope_survives_awaits_and_is_mutable() {
        with_lang("ru".to_string(), async {
            tokio::task::yield_now().await;
            assert_eq!(current_lang(), "ru");
            set_current_lang("en");
            assert_eq!(current_lang(), "en");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            assert_eq!(current_lang(), "en");
        })
        .await;
    }

    #[test]
    fn plural_handles_fractional_russian_numbers() {
        assert_eq!(plural(1.0, "день", "дня", Some("дней"), "ru"), "день");
        assert_eq!(plural(1.5, "день", "дня", Some("дней"), "ru"), "дня");
        assert_eq!(plural(2.5, "час", "часа", Some("часов"), "ru"), "часа");
        assert_eq!(plural(5.0, "день", "дня", Some("дней"), "ru"), "дней");
    }
}
