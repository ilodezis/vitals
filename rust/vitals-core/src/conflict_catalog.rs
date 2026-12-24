//! Conflict-engine data normalization + curated rule catalog, ported from
//! `vitals/services/conflict_catalog.py` and `supplements_service.slugify`.

use crate::db::Conn;
use crate::enums::{DOMAINS, RULE_TYPES, SEVERITIES};
use crate::errors::{CoreError, CoreResult};
use crate::timeutils::db_now;
use serde::Serialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

const INGREDIENTS_YAML: &str = include_str!("assets/ingredients.yaml");
const RULES_YAML: &str = include_str!("assets/conflict_rules.yaml");

const VALID_EVIDENCE: &[&str] = &["A", "B", "C"];
const REQUIRED_KEYS: &[&str] = &[
    "code",
    "rule_type",
    "domain_a",
    "condition_a",
    "domain_b",
    "condition_b",
    "severity",
    "message",
];
const CATALOG_FIELDS: &[&str] = &[
    "rule_type",
    "domain_a",
    "condition_a",
    "domain_b",
    "condition_b",
    "severity",
    "message",
    "params",
    "category",
    "source",
    "evidence",
];

// ── Ingredient normalization ─────────────────────────────────────────────────

struct IngredientIndex {
    keys: HashSet<String>,
    alias_pairs: Vec<(String, String)>,
}

fn ingredient_index() -> &'static IngredientIndex {
    static INDEX: OnceLock<IngredientIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let raw: BTreeMap<String, Vec<String>> = serde_saphyr::from_str(INGREDIENTS_YAML)
            .unwrap_or_else(|e| {
                tracing::error!("embedded ingredients.yaml failed to parse: {e}");
                BTreeMap::new()
            });
        let keys = raw.keys().cloned().collect::<HashSet<_>>();
        let mut alias_pairs: Vec<(String, String)> = Vec::new();
        for (key, aliases) in &raw {
            for alias in aliases {
                let normalized = normalize_text(alias);
                if !normalized.is_empty() {
                    alias_pairs.push((normalized, key.clone()));
                }
            }
        }
        alias_pairs.sort_by_key(|a| Reverse(a.0.chars().count()));
        IngredientIndex { keys, alias_pairs }
    })
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_digit() || c.is_ascii_lowercase() || ('а'..='я').contains(&c)
}

/// Lowercase, yo->e, drop apostrophes, collapse remaining punctuation/whitespace.
pub fn normalize_text(text: &str) -> String {
    let cleaned = text.trim().to_lowercase().replace('ё', "е");
    let cleaned = cleaned.replace(['\'', '’'], "");
    let mut out = String::new();
    let mut pending_space = false;
    for c in cleaned.chars() {
        if is_word_char(c) {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        } else {
            pending_space = true;
        }
    }
    out.trim().to_string()
}

fn transliterate(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let mapped: Option<&str> = match ch {
            'а' => Some("a"),
            'б' => Some("b"),
            'в' => Some("v"),
            'г' => Some("g"),
            'д' => Some("d"),
            'е' | 'ё' => Some("e"),
            'ж' => Some("zh"),
            'з' => Some("z"),
            'и' => Some("i"),
            'й' => Some("i"),
            'к' => Some("k"),
            'л' => Some("l"),
            'м' => Some("m"),
            'н' => Some("n"),
            'о' => Some("o"),
            'п' => Some("p"),
            'р' => Some("r"),
            'с' => Some("s"),
            'т' => Some("t"),
            'у' => Some("u"),
            'ф' => Some("f"),
            'х' => Some("kh"),
            'ц' => Some("ts"),
            'ч' => Some("ch"),
            'ш' => Some("sh"),
            'щ' => Some("shch"),
            'ъ' => Some(""),
            'ы' => Some("y"),
            'ь' => Some(""),
            'э' => Some("e"),
            'ю' => Some("yu"),
            'я' => Some("ya"),
            _ => None,
        };
        match mapped {
            Some(s) => out.push_str(s),
            None => out.push(ch),
        }
    }
    out
}

/// Stable conflict-match slug from a display name (transliterates Cyrillic).
pub fn slugify(name: &str) -> String {
    let s = name.trim().to_lowercase();
    let s = transliterate(&s);
    let mut out = String::new();
    let mut pending_sep = false;
    for c in s.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending_sep && !out.is_empty() {
                out.push('_');
            }
            pending_sep = false;
            out.push(c);
        } else {
            pending_sep = true;
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "supplement".to_string()
    } else {
        out
    }
}

/// Resolve a free-text ingredient/drug name to its stable canonical key.
pub fn normalize_ingredient(name: &str) -> String {
    let cleaned = normalize_text(name);
    if !cleaned.is_empty() {
        let index = ingredient_index();
        if index.keys.contains(&cleaned) {
            return cleaned;
        }
        let padded = format!(" {cleaned} ");
        for (alias, key) in &index.alias_pairs {
            if padded.contains(&format!(" {alias} ")) {
                return key.clone();
            }
        }
    }
    slugify(name)
}

// ── Curated rule catalog ─────────────────────────────────────────────────────

fn entry_str<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key).and_then(Value::as_str)
}

fn entry_missing_value(entry: &Value, key: &str) -> bool {
    match entry.get(key) {
        None => true,
        Some(Value::Null) => true,
        Some(Value::String(s)) if s.is_empty() => true,
        _ => false,
    }
}

const VALID_FIELD_OPERATORS: &[&str] = &[
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$in",
    "$nin",
    "$exists",
    "$contains",
];

fn validate_condition_operators(code: &str, condition: &Value) -> CoreResult<()> {
    let Some(obj) = condition.as_object() else {
        return Err(CoreError::Validation(format!(
            "{code}: condition must be an object"
        )));
    };
    for (key, val) in obj {
        match key.as_str() {
            "$any" | "$all" => {
                let Some(items) = val.as_array() else {
                    return Err(CoreError::Validation(format!(
                        "{code}: {key} must be an array"
                    )));
                };
                for item in items {
                    validate_condition_operators(code, item)?;
                }
            }
            "$not" => validate_condition_operators(code, val)?,
            // Legacy catalog entries (`glp1_oral_absorption_delay`,
            // `lab_sodium_low_general_caution`) carry condition-level `$exists`.
            "$exists" => {}
            k if k.starts_with('$') => {
                return Err(CoreError::Validation(format!(
                    "{code}: unknown condition operator {k:?}"
                )));
            }
            _ => {
                if let Some(ops) = val.as_object() {
                    if !ops.is_empty() && ops.keys().all(|k| k.starts_with('$')) {
                        for op in ops.keys() {
                            if !VALID_FIELD_OPERATORS.contains(&op.as_str()) {
                                return Err(CoreError::Validation(format!(
                                    "{code}: unknown field operator {op:?} on {key:?}"
                                )));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate one catalog entry (public for tests and callers).
pub fn validate_rule_entry(entry: &Value, seen_codes: &mut HashSet<String>) -> CoreResult<()> {
    let Some(obj) = entry.as_object() else {
        return Err(CoreError::Validation(format!(
            "conflict_rules.yaml: entry is not an object: {entry:?}"
        )));
    };
    let mut missing: Vec<&str> = Vec::new();
    for key in REQUIRED_KEYS {
        if !obj.contains_key(*key)
            || (*key != "condition_a" && *key != "condition_b" && entry_missing_value(entry, key))
        {
            missing.push(key);
        }
    }
    if !missing.is_empty() {
        return Err(CoreError::Validation(format!(
            "conflict_rules.yaml: entry missing {missing:?}: {entry:?}"
        )));
    }
    let code = entry_str(entry, "code").ok_or_else(|| {
        CoreError::Validation(format!("conflict_rules.yaml: invalid code: {entry:?}"))
    })?;
    if seen_codes.contains(code) {
        return Err(CoreError::Validation(format!(
            "conflict_rules.yaml: duplicate code {code:?}"
        )));
    }
    let rule_type = entry_str(entry, "rule_type").unwrap_or("");
    if !RULE_TYPES.contains(&rule_type) {
        return Err(CoreError::Validation(format!(
            "{code}: invalid rule_type {rule_type:?}"
        )));
    }
    let severity = entry_str(entry, "severity").unwrap_or("");
    if !SEVERITIES.contains(&severity) {
        return Err(CoreError::Validation(format!(
            "{code}: invalid severity {severity:?}"
        )));
    }
    let domain_a = entry_str(entry, "domain_a").unwrap_or("");
    if !DOMAINS.contains(&domain_a) {
        return Err(CoreError::Validation(format!(
            "{code}: invalid domain_a {domain_a:?}"
        )));
    }
    let domain_b = entry_str(entry, "domain_b").unwrap_or("");
    if !DOMAINS.contains(&domain_b) {
        return Err(CoreError::Validation(format!(
            "{code}: invalid domain_b {domain_b:?}"
        )));
    }
    if !entry.get("condition_a").is_some_and(Value::is_object)
        || !entry.get("condition_b").is_some_and(Value::is_object)
    {
        return Err(CoreError::Validation(format!(
            "{code}: condition_a/condition_b must be objects"
        )));
    }
    validate_condition_operators(code, &entry["condition_a"])?;
    validate_condition_operators(code, &entry["condition_b"])?;
    if let Some(evidence) = entry.get("evidence") {
        if !evidence.is_null() {
            let ev = evidence.as_str().unwrap_or("");
            if !VALID_EVIDENCE.contains(&ev) {
                return Err(CoreError::Validation(format!(
                    "{code}: invalid evidence {evidence:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Parse + validate `conflict_rules.yaml` once per process.
pub fn load_rule_catalog() -> CoreResult<&'static [Value]> {
    static CATALOG: OnceLock<Result<Vec<Value>, String>> = OnceLock::new();
    let cached = CATALOG.get_or_init(|| {
        let raw: Value = serde_saphyr::from_str(RULES_YAML)
            .map_err(|e| format!("conflict_rules.yaml: parse error: {e}"))?;
        let entries = match raw {
            Value::Null => Vec::new(),
            Value::Array(items) => items,
            other => {
                return Err(format!(
                    "conflict_rules.yaml: expected a list of rules, got {other:?}"
                ))
            }
        };
        let mut seen = HashSet::new();
        for entry in &entries {
            validate_rule_entry(entry, &mut seen).map_err(|e| e.to_string())?;
            if let Some(code) = entry_str(entry, "code") {
                seen.insert(code.to_string());
            }
        }
        Ok(entries)
    });
    match cached {
        Ok(entries) => Ok(entries.as_slice()),
        Err(e) => Err(CoreError::Validation(e.clone())),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncStats {
    pub inserted: usize,
    pub updated: usize,
    pub total: usize,
}

impl SyncStats {
    pub fn to_json(&self) -> Value {
        json!({
            "inserted": self.inserted,
            "updated": self.updated,
            "total": self.total,
        })
    }
}

/// Idempotent upsert of `conflict_rules.yaml` into `conflict_rules`,
/// keyed on `code`. Every catalog-owned field is refreshed on an existing row
/// except `active`, which is the user's toggle and is never touched.
pub async fn sync_catalog(conn: &mut Conn) -> CoreResult<SyncStats> {
    let catalog = load_rule_catalog()?;
    let existing_rows = conn
        .query_all(
            "SELECT id, code FROM conflict_rules WHERE code IS NOT NULL",
            vec![],
        )
        .await?;
    let mut existing: HashMap<String, i64> = HashMap::new();
    for row in existing_rows {
        if let (Some(code), Some(id)) = (
            crate::db::DbRowHelpers::str(&row, "code"),
            crate::db::DbRowHelpers::int(&row, "id"),
        ) {
            existing.insert(code, id);
        }
    }

    let mut inserted = 0usize;
    let mut updated = 0usize;
    let now = db_now();
    for entry in catalog {
        let code = entry_str(entry, "code").unwrap_or("");
        let rule_type = entry_str(entry, "rule_type").unwrap_or("");
        let domain_a = entry_str(entry, "domain_a").unwrap_or("");
        let domain_b = entry_str(entry, "domain_b").unwrap_or("");
        let severity = entry_str(entry, "severity").unwrap_or("");
        let message = entry_str(entry, "message").unwrap_or("");
        let condition_a = entry.get("condition_a").cloned().unwrap_or(json!({}));
        let condition_b = entry.get("condition_b").cloned().unwrap_or(json!({}));
        let params = entry.get("params").cloned().filter(|v| !v.is_null());
        let category = entry_str(entry, "category").map(str::to_string);
        let source = entry_str(entry, "source").map(str::to_string);
        let evidence = entry_str(entry, "evidence").map(str::to_string);

        if let Some(id) = existing.get(code).copied() {
            conn.execute(
                "UPDATE conflict_rules SET rule_type = ?, domain_a = ?, condition_a = ?, \
                 domain_b = ?, condition_b = ?, severity = ?, message = ?, params = ?, \
                 category = ?, source = ?, evidence = ?, updated_at = ? WHERE id = ?",
                vec![
                    rule_type.into(),
                    domain_a.into(),
                    crate::db::SqlVal::Json(condition_a),
                    domain_b.into(),
                    crate::db::SqlVal::Json(condition_b),
                    severity.into(),
                    message.into(),
                    crate::db::SqlVal::json_opt(params),
                    crate::db::SqlVal::text_opt(category),
                    crate::db::SqlVal::text_opt(source),
                    crate::db::SqlVal::text_opt(evidence),
                    now.into(),
                    id.into(),
                ],
            )
            .await?;
            updated += 1;
        } else {
            conn.insert(
                "INSERT INTO conflict_rules \
                 (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, \
                  message, params, category, source, evidence, active, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                vec![
                    code.into(),
                    rule_type.into(),
                    domain_a.into(),
                    crate::db::SqlVal::Json(condition_a),
                    domain_b.into(),
                    crate::db::SqlVal::Json(condition_b),
                    severity.into(),
                    message.into(),
                    crate::db::SqlVal::json_opt(params),
                    crate::db::SqlVal::text_opt(category),
                    crate::db::SqlVal::text_opt(source),
                    crate::db::SqlVal::text_opt(evidence),
                    true.into(),
                    now.into(),
                    now.into(),
                ],
            )
            .await?;
            inserted += 1;
        }
    }
    Ok(SyncStats {
        inserted,
        updated,
        total: catalog.len(),
    })
}

/// Expose the catalog field list for consumers building catalog rows.
pub fn catalog_fields() -> &'static [&'static str] {
    CATALOG_FIELDS
}
