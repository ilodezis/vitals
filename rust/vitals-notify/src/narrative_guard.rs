//! Check the morning brief's LLM paragraph against the numbers it was given.
//!
//! The model writes prose from a Garmin block; nothing stops it from saying "HRV
//! is low" when HRV is above the baseline. `contradictions` is a conservative,
//! pure-text check: it only flags a sentence clause when a metric alias and a
//! direction word appear in the same clause and the number disagrees with the
//! baseline. Anything ambiguous is left alone.
//!
//! Rules (see `contradictions`):
//!   * a "down" word (ниже, просел, упал, снизил, хуже, низкий) about a metric
//!     whose value is >= its baseline is a contradiction;
//!   * an "up" word (выше, вырос, повысил, поднял, лучше, высокий) about a metric
//!     whose value is <= its baseline is a contradiction;
//!   * any comparative word about a metric that has no baseline is a
//!     contradiction (the prompt forbids comparing without a norm);
//!   * a Body Battery clause that quotes a number equal to `body_battery_low`
//!     but not `body_battery_high` is a contradiction (the morning charge is the
//!     high).
//!
//! Ported from `vitals/services/proactive/narrative_guard.py`.

use crate::format::{py_g, value_as_f64};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

struct Alias {
    key: &'static str,
    label: &'static str,
    patterns: Vec<Regex>,
}

// metric key -> (English label, Russian/English alias regexes on normalized text)
static ALIASES: LazyLock<Vec<Alias>> = LazyLock::new(|| {
    let raw: &[(&'static str, &'static str, &[&'static str])] = &[
        (
            "hrv_avg",
            "HRV",
            &[r"\bhrv\b", r"\bвср\b", r"вариабельност"],
        ),
        (
            "sleep_score",
            "sleep",
            &[
                r"\bсон\b",
                r"\bсна\b",
                r"\bсну\b",
                r"\bсне\b",
                r"\bсном\b",
                r"\bсны\b",
                r"\bsleep\b",
            ],
        ),
        (
            "resting_hr",
            "resting HR",
            &[
                r"\bпульс\s+поко\w*",
                r"\bчсс\s+поко\w*",
                r"\bresting\s+hr\b",
            ],
        ),
        (
            "body_battery_high",
            "body_battery_high",
            &[r"body\s*battery", r"\bбатаре\w*", r"\bbb\b"],
        ),
        (
            "spo2_lowest",
            "spo2_lowest",
            &[r"\bspo2\b", r"сатурац", r"кислород"],
        ),
    ];
    raw.iter()
        .map(|(key, label, patterns)| Alias {
            key,
            label,
            patterns: patterns
                .iter()
                .map(|p| Regex::new(p).expect("static alias regex"))
                .collect(),
        })
        .collect()
});

const DOWN: &[&str] = &[
    r"\bниже\b",
    r"\bпросел\w*",
    r"\bупал\w*",
    r"\bснизил\w*",
    r"\bснижен\w*",
    r"\bхуже\b",
    r"\bнизк(?:ий|ая|ое|ие)\s+(?:уров\w*|показат\w*|значен\w*|балл\w*)\b",
];
const UP: &[&str] = &[
    r"\bвыше\b",
    r"\bвырос\w*",
    r"\bповыс\w*",
    r"\bповышен\w*",
    r"\bподнял\w*",
    r"\bлучше\b",
    r"\bвысок(?:ий|ая|ое|ие)\s+(?:уров\w*|показат\w*|значен\w*|балл\w*)\b",
];

static DOWN_RE: LazyLock<Regex> = LazyLock::new(|| {
    let joined = DOWN
        .iter()
        .map(|p| format!("(?:{p})"))
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&joined).expect("static down regex")
});
static UP_RE: LazyLock<Regex> = LazyLock::new(|| {
    let joined = UP
        .iter()
        .map(|p| format!("(?:{p})"))
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&joined).expect("static up regex")
});
static NEGATION_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bне\s*(?:очень\s*|слишком\s*|так\s*)?$").expect("static negation regex")
});
static SENTENCE_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.!?\n]+").expect("static sentence split regex"));
static CLAUSE_SPLIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r",|:|;|\s+а\s+|\s+но\s+|\s+и\s+").expect("static clause split regex")
});
static NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+(?:[.,]\d+)?").expect("static number regex"));

fn normalize(text: &str) -> String {
    text.to_lowercase().replace('ё', "е")
}

fn num(value: Option<&Value>) -> Option<f64> {
    match value? {
        // bool is deliberately not a number here (Python rejects isinstance bool).
        Value::Bool(_) | Value::Null => None,
        other => value_as_f64(other),
    }
}

fn metrics_in(clause: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    for alias in ALIASES.iter() {
        if alias.patterns.iter().any(|pat| pat.is_match(clause)) {
            found.push(alias.key);
        }
    }
    found
}

/// Return (direction, matched word) for comparative words not negated by 'не'.
fn direction_words(clause: &str) -> Vec<(&'static str, String)> {
    let mut hits = Vec::new();
    for (direction, regex) in [("down", &*DOWN_RE), ("up", &*UP_RE)] {
        for m in regex.find_iter(clause) {
            if NEGATION_BEFORE.is_match(&clause[..m.start()]) {
                continue;
            }
            hits.push((direction, m.as_str().to_string()));
        }
    }
    hits
}

fn label_for(key: &str) -> &'static str {
    ALIASES
        .iter()
        .find(|a| a.key == key)
        .map(|a| a.label)
        .unwrap_or("")
}

fn clause_reasons(
    clause: &str,
    key: &str,
    garmin: &Map<String, Value>,
    baseline: &Map<String, Value>,
) -> Vec<String> {
    let mut reasons = Vec::new();

    let directions = direction_words(clause);
    let has_down = directions.iter().any(|(d, _)| *d == "down");
    let has_up = directions.iter().any(|(d, _)| *d == "up");
    // Mixed up/down words in one clause are ambiguous; skip the direction check.
    if has_down ^ has_up {
        if let Some((direction, word)) = directions.first() {
            let base = num(baseline.get(key));
            let value = num(garmin.get(key));
            match (base, value) {
                (None, _) => reasons.push(format!(
                    "comparative claim '{word}' but no baseline to compare against"
                )),
                (Some(base), Some(value)) => {
                    if *direction == "down" && value >= base {
                        reasons.push(format!(
                            "claimed '{word}' (down) but value {} >= baseline {}",
                            py_g(value),
                            py_g(base)
                        ));
                    } else if *direction == "up" && value <= base {
                        reasons.push(format!(
                            "claimed '{word}' (up) but value {} <= baseline {}",
                            py_g(value),
                            py_g(base)
                        ));
                    }
                }
                (Some(_), None) => {}
            }
        }
    }

    if key == "body_battery_high" {
        let low = num(garmin.get("body_battery_low"));
        let high = num(garmin.get("body_battery_high"));
        if let (Some(low), Some(high)) = (low, high) {
            if (low - high).abs() > 1e-6 {
                let mut quoted_low: Option<String> = None;
                let mut quoted_high = false;
                for m in NUMBER.find_iter(clause) {
                    let token = m.as_str();
                    if let Ok(parsed) = token.replace(',', ".").parse::<f64>() {
                        if (parsed - high).abs() <= 1e-6 {
                            quoted_high = true;
                        } else if (parsed - low).abs() <= 1e-6 && quoted_low.is_none() {
                            quoted_low = Some(token.to_string());
                        }
                    }
                }
                // Only flag when low is quoted without high (e.g. "from 25 to 85" is truthful).
                if let Some(token) = quoted_low {
                    if !quoted_high {
                        reasons.push(format!(
                            "quotes {token}, which is body_battery_low, not body_battery_high ({})",
                            py_g(high)
                        ));
                    }
                }
            }
        }
    }

    reasons
}

/// Return short English descriptions of claims in `text` that contradict `garmin`.
///
/// `garmin` is the brief's garmin block: metric values at the top level and
/// `garmin["baseline"]` as `{metric: mean}`. Missing or None values make a
/// claim unverifiable, which is not flagged (except the no-baseline rule).
/// Empty list means no contradiction was found.
pub fn contradictions(text: &str, garmin: &Value) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let empty = Map::new();
    let garmin_obj = garmin.as_object().unwrap_or(&empty);
    let baseline = garmin_obj
        .get("baseline")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let normalized = normalize(text);
    let mut problems = Vec::new();
    for sentence in SENTENCE_SPLIT.split(&normalized) {
        for raw_clause in CLAUSE_SPLIT.split(sentence) {
            let clause = raw_clause.trim();
            if clause.is_empty() {
                continue;
            }
            let metrics = metrics_in(clause);
            // A clause naming two metrics is ambiguous about which one a word refers to.
            if metrics.len() != 1 {
                continue;
            }
            let key = metrics[0];
            let reasons = clause_reasons(clause, key, garmin_obj, baseline);
            if !reasons.is_empty() {
                problems.push(format!("{}: {}", label_for(key), reasons.join("; ")));
            }
        }
    }
    problems
}

/// True when `contradictions` finds nothing in `text`.
pub fn is_clean(text: &str, garmin: &Value) -> bool {
    contradictions(text, garmin).is_empty()
}
