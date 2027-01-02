//! Cross-domain conflict engine (framework), ported from
//! `vitals/services/conflict_engine.py`.

use crate::alerts_service;
use crate::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use crate::errors::{CoreError, CoreResult};
use crate::timeutils::today_local;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

const ENTITY_REF_MAX: usize = 128;

fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// A firing violation. Serializes to the Python `Violation.to_dict()` shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Violation {
    pub rule_id: Option<i64>,
    pub rule_type: String,
    pub severity: String,
    pub message: String,
    pub domain_a: String,
    pub domain_b: String,
    #[serde(default = "empty_object")]
    pub params: Value,
    pub category: Option<String>,
    pub source: Option<String>,
    pub evidence: Option<String>,
    /// Refs of the catalog entities the rule matched, sorted. Not part of
    /// `to_dict()` (skipped on serialization).
    #[serde(default, skip_serializing)]
    pub entity_refs: Vec<String>,
}

impl Violation {
    /// A record that is already there. Not a catalog rule, so it has no id and
    /// raises no alert; it blocks like one until the owner overrides it.
    pub fn duplicate(domain: &str, message: String, params: Value) -> Self {
        Self {
            rule_id: None,
            rule_type: "duplicate".to_string(),
            severity: "block".to_string(),
            message,
            domain_a: domain.to_string(),
            domain_b: domain.to_string(),
            params,
            category: None,
            source: None,
            evidence: None,
            entity_refs: Vec::new(),
        }
    }

    pub fn is_blocking(&self) -> bool {
        self.severity == "block"
    }

    pub fn alert_key(&self) -> String {
        match self.rule_id {
            Some(id) => format!("conflict:{id}"),
            None => "conflict:None".to_string(),
        }
    }

    pub fn to_dict(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn to_json(&self) -> Value {
        self.to_dict()
    }
}

// ── Domain resolver registry ─────────────────────────────────────────────────

#[async_trait]
pub trait DomainResolver: Send + Sync {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>>;
}

type ResolverMap = HashMap<String, Arc<dyn DomainResolver>>;

fn resolver_map() -> &'static RwLock<ResolverMap> {
    static RESOLVERS: OnceLock<RwLock<ResolverMap>> = OnceLock::new();
    RESOLVERS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register how to read a domain's current active state. Re-registering
/// replaces the previous resolver.
pub fn register_domain_resolver(domain: &str, resolver: Arc<dyn DomainResolver>) {
    if let Ok(mut map) = resolver_map().write() {
        map.insert(domain.to_string(), resolver);
    }
}

/// Drop all registered resolvers (test isolation).
pub fn clear_domain_resolvers() {
    if let Ok(mut map) = resolver_map().write() {
        map.clear();
    }
}

fn get_resolver(domain: &str) -> Option<Arc<dyn DomainResolver>> {
    resolver_map()
        .read()
        .ok()
        .and_then(|map| map.get(domain).cloned())
}

// ── Predicate matcher ────────────────────────────────────────────────────────

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn as_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
        (Value::Bool(x), Value::Number(n)) | (Value::Number(n), Value::Bool(x)) => n
            .as_f64()
            .map(|n| (if *x { 1.0 } else { 0.0 }) == n)
            .unwrap_or(false),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| py_eq(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).map(|v2| py_eq(v, v2)).unwrap_or(false))
        }
        _ => false,
    }
}

fn py_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (as_number(a), as_number(b)) {
        return x.partial_cmp(&y);
    }
    if let (Value::String(x), Value::String(y)) = (a, b) {
        return Some(x.cmp(y));
    }
    None
}

/// Python `needle in container` membership; `Err(())` models TypeError.
fn contains_member(container: &Value, needle: &Value) -> Result<bool, ()> {
    match container {
        Value::String(s) => match needle {
            Value::String(n) => Ok(s.contains(n)),
            _ => Err(()),
        },
        Value::Array(items) => Ok(items.iter().any(|item| py_eq(item, needle))),
        Value::Object(map) => match needle {
            Value::String(n) => Ok(map.contains_key(n)),
            _ => Err(()),
        },
        _ => Err(()),
    }
}

fn looks_like_operator_dict(value: &Value) -> bool {
    match value {
        Value::Object(map) => !map.is_empty() && map.keys().all(|k| k.starts_with('$')),
        _ => false,
    }
}

/// Evaluate an operator dict against one field's actual value (implicit AND of
/// all operators). Type mismatches fail closed.
fn apply_operators(actual: Option<&Value>, ops: &Map<String, Value>) -> bool {
    let null = Value::Null;
    let actual_value = actual.unwrap_or(&null);
    for (op, expected) in ops {
        let ok = match op.as_str() {
            "$gt" => {
                if actual.is_none() {
                    false
                } else {
                    match py_cmp(actual_value, expected) {
                        Some(Ordering::Greater) => true,
                        Some(_) => false,
                        None => return false,
                    }
                }
            }
            "$gte" => {
                if actual.is_none() {
                    false
                } else {
                    match py_cmp(actual_value, expected) {
                        Some(Ordering::Greater | Ordering::Equal) => true,
                        Some(_) => false,
                        None => return false,
                    }
                }
            }
            "$lt" => {
                if actual.is_none() {
                    false
                } else {
                    match py_cmp(actual_value, expected) {
                        Some(Ordering::Less) => true,
                        Some(_) => false,
                        None => return false,
                    }
                }
            }
            "$lte" => {
                if actual.is_none() {
                    false
                } else {
                    match py_cmp(actual_value, expected) {
                        Some(Ordering::Less | Ordering::Equal) => true,
                        Some(_) => false,
                        None => return false,
                    }
                }
            }
            "$in" => match contains_member(expected, actual_value) {
                Ok(true) => true,
                _ => return false,
            },
            "$nin" => match contains_member(expected, actual_value) {
                Ok(false) => true,
                _ => return false,
            },
            "$exists" => actual.is_some() == truthy(Some(expected)),
            "$contains" => {
                if actual.is_none() {
                    false
                } else {
                    match contains_member(actual_value, expected) {
                        Ok(true) => true,
                        _ => return false,
                    }
                }
            }
            other => {
                tracing::warn!(
                    operator = other,
                    "conflict_engine: unknown operator rejected (fail-closed)"
                );
                return false;
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

fn field_matches(actual: Option<&Value>, expected: &Value) -> bool {
    if looks_like_operator_dict(expected) {
        if let Some(ops) = expected.as_object() {
            return apply_operators(actual, ops);
        }
        return false;
    }
    let null = Value::Null;
    py_eq(actual.unwrap_or(&null), expected)
}

/// Predicate match: every key in `condition` must hold against `item`.
pub fn matches(condition: &Value, item: &Value) -> bool {
    let Some(cond) = condition.as_object() else {
        return false;
    };
    for (key, expected) in cond {
        match key.as_str() {
            "$any" => {
                let Some(items) = expected.as_array() else {
                    return false;
                };
                if !items.iter().any(|c| matches(c, item)) {
                    return false;
                }
            }
            "$all" => {
                let Some(items) = expected.as_array() else {
                    return false;
                };
                if !items.iter().all(|c| matches(c, item)) {
                    return false;
                }
            }
            "$not" => {
                if matches(expected, item) {
                    return false;
                }
            }
            _ => {
                let actual = item.get(key).filter(|v| !v.is_null());
                if !field_matches(actual, expected) {
                    return false;
                }
            }
        }
    }
    true
}

// ── Rule loading ─────────────────────────────────────────────────────────────

struct Rule {
    id: i64,
    rule_type: String,
    domain_a: String,
    condition_a: Value,
    domain_b: String,
    condition_b: Value,
    severity: String,
    message: String,
    params: Value,
    category: Option<String>,
    source: Option<String>,
    evidence: Option<String>,
}

fn json_object_or_empty(value: Option<Value>) -> Value {
    match value {
        Some(Value::Object(m)) => Value::Object(m),
        _ => Value::Object(Map::new()),
    }
}

/// Python's `condition or {}` for JSON condition columns: falsy values become
/// an empty match-all object, while a truthy non-object is preserved so
/// `matches()` rejects it (instead of silently matching everything).
fn condition_or_empty(value: Option<Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::Bool(false)) => Value::Object(Map::new()),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Value::Object(Map::new()),
        Some(Value::String(s)) if s.is_empty() => Value::Object(Map::new()),
        Some(Value::Array(a)) if a.is_empty() => Value::Object(Map::new()),
        Some(Value::Object(m)) => Value::Object(m),
        Some(other) => other,
    }
}

fn parse_rule(row: &DbRow) -> CoreResult<Rule> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Internal("conflict_rule row missing id".to_string()))?;
    let condition_a = condition_or_empty(row.json("condition_a"));
    let condition_b = condition_or_empty(row.json("condition_b"));
    let params = json_object_or_empty(row.json("params"));
    Ok(Rule {
        id,
        rule_type: row.str("rule_type").unwrap_or_default(),
        domain_a: row.str("domain_a").unwrap_or_default(),
        condition_a,
        domain_b: row.str("domain_b").unwrap_or_default(),
        condition_b,
        severity: row.str("severity").unwrap_or_default(),
        message: row.str("message").unwrap_or_default(),
        params,
        category: row.opt_str("category"),
        source: row.opt_str("source"),
        evidence: row.opt_str("evidence"),
    })
}

async fn rules_touching(conn: &mut Conn, domain: &str) -> CoreResult<Vec<Rule>> {
    let rows = conn
        .query_all(
            "SELECT * FROM conflict_rules WHERE active = ? AND (domain_a = ? OR domain_b = ?)",
            vec![SqlVal::Bool(true), domain.into(), domain.into()],
        )
        .await?;
    rows.iter().map(parse_rule).collect()
}

// ── Evaluation ───────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Item {
    value: Value,
    proposed: bool,
}

fn normalize_proposed(proposed_state: Option<Value>) -> Vec<Value> {
    match proposed_state {
        None => vec![],
        Some(Value::Null) => vec![],
        Some(Value::Object(map)) => vec![Value::Object(map)],
        Some(Value::Array(items)) => items.into_iter().filter(|item| item.is_object()).collect(),
        _ => vec![],
    }
}

async fn domain_items(
    conn: &mut Conn,
    domain: &str,
    changed_domain: &str,
    proposed_items: &[Value],
) -> CoreResult<Vec<Item>> {
    let mut items: Vec<Item> = Vec::new();
    if let Some(resolver) = get_resolver(domain) {
        for value in resolver.resolve(conn).await? {
            items.push(Item {
                value,
                proposed: false,
            });
        }
    }
    if domain == changed_domain {
        let edited: Vec<&Value> = proposed_items
            .iter()
            .filter_map(|p| p.get("id").filter(|v| !v.is_null()))
            .collect();
        if !edited.is_empty() {
            items.retain(|item| match item.value.get("id").filter(|v| !v.is_null()) {
                None => true,
                Some(id) => !edited.iter().any(|e| py_eq(id, e)),
            });
        }
        for value in proposed_items {
            items.push(Item {
                value: value.clone(),
                proposed: true,
            });
        }
    }
    Ok(items)
}

fn is_timing_rule(rule_type: &str) -> bool {
    rule_type == "timing_separation"
}

fn firing_pairs(rule_type: &str, matches_a: &[Item], matches_b: &[Item]) -> Vec<(Item, Item)> {
    let timing = is_timing_rule(rule_type);
    let mut pairs = Vec::new();
    for a in matches_a {
        for b in matches_b {
            if timing {
                let a_slot = a.value.get("timing_slot");
                let b_slot = b.value.get("timing_slot");
                if !(truthy(a_slot) && b_slot.is_some() && py_eq(a_slot.unwrap(), b_slot.unwrap()))
                {
                    continue;
                }
            }
            pairs.push((a.clone(), b.clone()));
        }
    }
    pairs
}

fn entity_refs(pairs: &[(Item, Item)]) -> Vec<String> {
    let mut refs = BTreeSet::new();
    for (a, b) in pairs {
        for item in [a, b] {
            if let Some(Value::String(r)) = item.value.get("ref") {
                refs.insert(r.clone());
            }
        }
    }
    refs.into_iter().collect()
}

/// The `entity_ref` a violation's alert is stored under: the matched entities
/// when it has any, else `fallback`.
pub fn alert_entity_ref(violation: &Violation, fallback: &str) -> String {
    if violation.entity_refs.is_empty() {
        return fallback.to_string();
    }
    violation
        .entity_refs
        .join(",")
        .chars()
        .take(ENTITY_REF_MAX)
        .collect()
}

/// Evaluate active rules touching `domain`. Pure read — returns firing
/// violations, writes nothing.
pub async fn evaluate(
    conn: &mut Conn,
    domain: &str,
    proposed_state: Option<Value>,
    include_day_end: bool,
) -> CoreResult<Vec<Violation>> {
    let proposed_items = normalize_proposed(proposed_state);
    let proposed_active = !proposed_items.is_empty();
    let rules = rules_touching(conn, domain).await?;
    let mut cached_domains: HashMap<String, Vec<Item>> = HashMap::new();
    let mut violations = Vec::new();
    for rule in rules {
        if !include_day_end && truthy(rule.params.get("day_end_only")) {
            continue;
        }
        if !cached_domains.contains_key(&rule.domain_a) {
            let loaded = domain_items(conn, &rule.domain_a, domain, &proposed_items).await?;
            cached_domains.insert(rule.domain_a.clone(), loaded);
        }
        if !cached_domains.contains_key(&rule.domain_b) {
            let loaded = domain_items(conn, &rule.domain_b, domain, &proposed_items).await?;
            cached_domains.insert(rule.domain_b.clone(), loaded);
        }
        let matches_a: Vec<Item> = cached_domains[&rule.domain_a]
            .iter()
            .filter(|it| matches(&rule.condition_a, &it.value))
            .cloned()
            .collect();
        let matches_b: Vec<Item> = cached_domains[&rule.domain_b]
            .iter()
            .filter(|it| matches(&rule.condition_b, &it.value))
            .cloned()
            .collect();
        let pairs = firing_pairs(&rule.rule_type, &matches_a, &matches_b);
        if pairs.is_empty() {
            continue;
        }
        if proposed_active && !pairs.iter().any(|(a, b)| a.proposed || b.proposed) {
            continue;
        }

        let mut message = rule.message.clone();
        let mut severity = rule.severity.clone();
        let mut lab_markers: Vec<String> = Vec::new();
        for (a, b) in &pairs {
            if rule.domain_a == "labs" {
                if let Some(Value::String(marker)) = a.value.get("marker") {
                    if !marker.is_empty() {
                        lab_markers.push(marker.clone());
                    }
                }
            }
            if rule.domain_b == "labs" {
                if let Some(Value::String(marker)) = b.value.get("marker") {
                    if !marker.is_empty() {
                        lab_markers.push(marker.clone());
                    }
                }
            }
        }
        if !lab_markers.is_empty() {
            let placeholders = vec!["?"; lab_markers.len()].join(", ");
            let sql = format!(
                "SELECT date FROM lab_results WHERE marker IN ({placeholders}) \
                 ORDER BY date DESC LIMIT 1"
            );
            let params: Vec<SqlVal> = lab_markers
                .iter()
                .map(|m| SqlVal::from(m.as_str()))
                .collect();
            if let Some(row) = conn.query_one(&sql, params).await? {
                if let Some(matched_date) = row.date("date") {
                    let days_old = (today_local() - matched_date).get_days();
                    if days_old > 180 {
                        severity = "note".to_string();
                        let date_str = format!(
                            "{:02}.{:02}.{:04}",
                            matched_date.day(),
                            matched_date.month(),
                            matched_date.year()
                        );
                        if !message.contains("по анализу от") {
                            message = format!("{message} (по анализу от {date_str})");
                        }
                    }
                }
            }
        }

        violations.push(Violation {
            rule_id: Some(rule.id),
            rule_type: rule.rule_type.clone(),
            severity,
            message,
            domain_a: rule.domain_a.clone(),
            domain_b: rule.domain_b.clone(),
            params: rule.params.clone(),
            category: rule.category.clone(),
            source: rule.source.clone(),
            evidence: rule.evidence.clone(),
            entity_refs: entity_refs(&pairs),
        });
    }
    Ok(violations)
}

/// Evaluate + apply the override flow. Raises [`CoreError::ConflictBlocked`]
/// when a `block` violation fires without `override`.
pub async fn enforce(
    conn: &mut Conn,
    domain: &str,
    proposed_state: Option<Value>,
    override_flag: bool,
    entity_ref: &str,
    include_day_end: bool,
) -> CoreResult<Vec<Violation>> {
    let violations = evaluate(conn, domain, proposed_state, include_day_end).await?;
    let blocking: Vec<&Violation> = violations.iter().filter(|v| v.is_blocking()).collect();
    if !blocking.is_empty() && !override_flag {
        let message = blocking
            .iter()
            .map(|v| v.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        let message = if message.is_empty() {
            "Conflict".to_string()
        } else {
            message
        };
        return Err(CoreError::conflict(message, violations));
    }
    for v in &violations {
        let overridden = v.is_blocking() && override_flag;
        let reference = alert_entity_ref(v, entity_ref);
        if !v.entity_refs.is_empty() {
            alerts_service::resolve_superseded(conn, &v.alert_key(), Some(&reference), None)
                .await?;
        }
        alerts_service::raise_alert(
            conn,
            domain,
            &v.severity,
            &v.message,
            &v.alert_key(),
            &reference,
            overridden,
        )
        .await?;
    }
    Ok(violations)
}

/// Bring the conflict alerts of rules touching `domain` in line with the
/// current state. A dismissed rule is left alone.
pub async fn reconcile(conn: &mut Conn, domain: &str) -> CoreResult<()> {
    let violations = evaluate(conn, domain, None, false).await?;
    let mut fired: HashMap<i64, Violation> = HashMap::new();
    for v in violations {
        if let Some(id) = v.rule_id {
            fired.insert(id, v);
        }
    }
    let rules = rules_touching(conn, domain).await?;
    let mut active_by_key: HashMap<String, Vec<DbRow>> = HashMap::new();
    for alert in alerts_service::list_active(conn, None).await? {
        if let Some(key) = alert.str("alert_key") {
            active_by_key.entry(key).or_default().push(alert);
        }
    }
    for rule in rules {
        if truthy(rule.params.get("day_end_only")) {
            continue;
        }
        let key = format!("conflict:{}", rule.id);
        let Some(rows) = active_by_key.get(&key) else {
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let Some(v) = fired.get(&rule.id) else {
            alerts_service::resolve_superseded(conn, &key, None, None).await?;
            continue;
        };
        if v.entity_refs.is_empty() {
            continue;
        }
        let reference = alert_entity_ref(v, "");
        let has_ref = rows
            .iter()
            .any(|r| r.opt_str("entity_ref").as_deref() == Some(reference.as_str()));
        if !has_ref {
            let row_domain = rows[0].str("domain").unwrap_or_default();
            let overridden = rows
                .iter()
                .any(|r| r.v("override_at").map(|v| !v.is_null()).unwrap_or(false));
            alerts_service::raise_alert(
                conn,
                &row_domain,
                &v.severity,
                &v.message,
                &key,
                &reference,
                overridden,
            )
            .await?;
        }
        alerts_service::resolve_superseded(conn, &key, Some(&reference), None).await?;
    }
    Ok(())
}

/// Like [`enforce`], but for `day_end_only` rules specifically. Also resolves
/// the alert for any `day_end_only` rule touching `domain` that is not
/// currently violated.
pub async fn enforce_day_end(
    conn: &mut Conn,
    domain: &str,
    entity_ref: &str,
) -> CoreResult<Vec<Violation>> {
    let violations = evaluate(conn, domain, None, true).await?;
    let mut fired: HashMap<i64, Violation> = HashMap::new();
    for v in &violations {
        if truthy(v.params.get("day_end_only")) {
            if let Some(id) = v.rule_id {
                fired.insert(id, v.clone());
            }
        }
    }
    let day_end_rules: Vec<Rule> = rules_touching(conn, domain)
        .await?
        .into_iter()
        .filter(|r| truthy(r.params.get("day_end_only")))
        .collect();
    for rule in day_end_rules {
        let key = format!("conflict:{}", rule.id);
        let Some(v) = fired.get(&rule.id) else {
            alerts_service::resolve_superseded(conn, &key, None, None).await?;
            continue;
        };
        alerts_service::resolve_superseded(conn, &key, Some(entity_ref), None).await?;
        alerts_service::raise_alert(
            conn,
            domain,
            &v.severity,
            &v.message,
            &key,
            entity_ref,
            false,
        )
        .await?;
    }
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_non_object_condition_never_matches() {
        let mut row = DbRow::new();
        row.insert("id".to_string(), json!(1));
        row.insert("rule_type".to_string(), json!("hard_block"));
        row.insert("domain_a".to_string(), json!("weight"));
        row.insert("condition_a".to_string(), json!("not-an-object"));
        row.insert("domain_b".to_string(), json!("weight"));
        row.insert("condition_b".to_string(), Value::Null);
        row.insert("severity".to_string(), json!("block"));
        row.insert("message".to_string(), json!("bad"));
        row.insert("params".to_string(), json!({}));
        let rule = parse_rule(&row).expect("rule");
        assert!(!matches(&rule.condition_a, &json!({"x": 1})));
        assert!(matches(&rule.condition_b, &json!({"x": 1})));
    }
}
