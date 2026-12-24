//! Conflict rules browsing & toggle service.
//! Ported from `vitals/services/conflict_service.py`.

use std::collections::HashSet;

use serde_json::{json, Value};
use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::timeutils::db_now;
use vitals_core::{params, CoreResult};

const CATEGORY_ORDER: &[&str] = &[
    "absorption",
    "pharmacogenomics",
    "dermatology",
    "lab_safety",
    "glp1",
    "contraindication",
];

/// Rule ids with an active (unresolved) alert right now — the conflict engine
/// stamps `alert_key = "conflict:{rule_id}"`. Parsed once here: the id is the
/// part after the first `:` and must be all ASCII digits (Python
/// `partition(":")` + `isdigit()`).
pub async fn get_firing_rule_ids(conn: &mut Conn) -> CoreResult<Vec<i64>> {
    let rows = conn
        .query_all(
            "SELECT alert_key FROM system_alerts WHERE resolved_at IS NULL AND alert_key LIKE 'conflict:%'",
            vec![],
        )
        .await?;
    let mut ids: Vec<i64> = Vec::new();
    for row in rows {
        let key = row.str("alert_key").unwrap_or_default();
        let Some((_, raw_id)) = key.split_once(':') else {
            continue;
        };
        if raw_id.is_empty() || !raw_id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(id) = raw_id.parse::<i64>() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

/// All rules ordered by category, code, filtered by domain and severity.
pub async fn list_rules(
    conn: &mut Conn,
    domain: Option<&str>,
    severity: Option<&str>,
) -> CoreResult<Vec<DbRow>> {
    let rows = conn
        .query_all(
            "SELECT * FROM conflict_rules ORDER BY category, code",
            vec![],
        )
        .await?;
    let domain = domain.filter(|d| !d.is_empty());
    let severity = severity.filter(|s| !s.is_empty());
    Ok(rows
        .into_iter()
        .filter(|r| {
            if let Some(domain) = domain {
                if !matches_domain(r, domain) {
                    return false;
                }
            }
            if let Some(severity) = severity {
                if r.str("severity").as_deref() != Some(severity) {
                    return false;
                }
            }
            true
        })
        .collect())
}

/// Does a rule touch `domain` on either side?
pub fn matches_domain(row: &DbRow, domain: &str) -> bool {
    row.str("domain_a").as_deref() == Some(domain) || row.str("domain_b").as_deref() == Some(domain)
}

/// Does a rule belong to `category` (None/empty column only matches when the
/// stored value equals the filter)?
pub fn matches_category(row: &DbRow, category: &str) -> bool {
    row.opt_str("category").as_deref() == Some(category)
}

/// Toggle a rule on or off. Returns the refreshed row, or `None` if unknown.
pub async fn toggle_rule(conn: &mut Conn, rule_id: i64, active: bool) -> CoreResult<Option<DbRow>> {
    let updated = conn
        .execute(
            "UPDATE conflict_rules SET active = ?, updated_at = ? WHERE id = ?",
            params![active, db_now(), rule_id],
        )
        .await?;
    if updated == 0 {
        return Ok(None);
    }
    conn.query_one(
        "SELECT * FROM conflict_rules WHERE id = ?",
        params![rule_id],
    )
    .await
}

fn hours_for(row: &DbRow) -> Value {
    if row.str("rule_type").as_deref() != Some("timing_separation") {
        return Value::Null;
    }
    match row.opt_json("params") {
        Some(Value::Object(params)) => params.get("hours").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// The raw catalog in storage order plus the ids firing right now. Both the
/// REST interactions view and the MCP `get_alerts(view="rules")` surface build
/// from this single read so ordering and `alert_key` parsing stay identical.
pub struct RuleCatalog {
    pub rules: Vec<DbRow>,
    pub firing_ids: Vec<i64>,
}

pub async fn load_catalog(conn: &mut Conn) -> CoreResult<RuleCatalog> {
    let rules = conn
        .query_all("SELECT * FROM conflict_rules", vec![])
        .await?;
    let firing_ids = get_firing_rule_ids(conn).await?;
    Ok(RuleCatalog { rules, firing_ids })
}

/// Rules for the MCP rules view: optional category and domain (either side)
/// filters, in catalog order, each paired with whether it is firing now.
pub async fn list_rules_with_firing(
    conn: &mut Conn,
    domain: Option<&str>,
    category: Option<&str>,
) -> CoreResult<Vec<(DbRow, bool)>> {
    let catalog = load_catalog(conn).await?;
    let firing_set: HashSet<i64> = catalog.firing_ids.iter().copied().collect();
    let domain = domain.filter(|d| !d.is_empty());
    let category = category.filter(|c| !c.is_empty());
    let out = catalog
        .rules
        .into_iter()
        .filter(|row| {
            if let Some(category) = category {
                if !matches_category(row, category) {
                    return false;
                }
            }
            if let Some(domain) = domain {
                if !matches_domain(row, domain) {
                    return false;
                }
            }
            true
        })
        .map(|row| {
            let id = row.int("id").unwrap_or_default();
            let firing = firing_set.contains(&id);
            (row, firing)
        })
        .collect();
    Ok(out)
}

/// Collect interactions view data in one round-trip. Preserves catalog (DB)
/// order like Python's `conflict_service.collect`.
pub async fn collect(
    conn: &mut Conn,
    domain: Option<&str>,
    severity: Option<&str>,
) -> CoreResult<Value> {
    let catalog = load_catalog(conn).await?;
    let all_rules = catalog.rules;
    let firing_ids = catalog.firing_ids;
    let firing_set: HashSet<i64> = firing_ids.iter().copied().collect();

    let mut all_domains_set: HashSet<String> = HashSet::new();
    for r in &all_rules {
        for col in ["domain_a", "domain_b"] {
            if let Some(d) = r.str(col) {
                if !d.is_empty() {
                    all_domains_set.insert(d);
                }
            }
        }
    }
    let mut all_domains: Vec<String> = all_domains_set.into_iter().collect();
    all_domains.sort();

    let domain = domain.filter(|d| !d.is_empty() && *d != "all");
    let severity = severity.filter(|s| !s.is_empty() && *s != "all");
    let filtered: Vec<&DbRow> = all_rules
        .iter()
        .filter(|r| {
            if let Some(domain) = domain {
                if !matches_domain(r, domain) {
                    return false;
                }
            }
            if let Some(severity) = severity {
                if r.str("severity").as_deref() != Some(severity) {
                    return false;
                }
            }
            true
        })
        .collect();

    let mut rule_items: Vec<Value> = Vec::with_capacity(filtered.len());
    for r in &filtered {
        let id = r.int("id").unwrap_or_default();
        let category = r
            .str("category")
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "other".to_string());
        rule_items.push(json!({
            "id": id,
            "code": r.opt_str("code"),
            "rule_type": r.str("rule_type").unwrap_or_default(),
            "domain_a": r.str("domain_a").unwrap_or_default(),
            "domain_b": r.str("domain_b").unwrap_or_default(),
            "severity": r.str("severity").unwrap_or_default(),
            "message": r.str("message").unwrap_or_default(),
            "category": category,
            "source": r.opt_str("source"),
            "evidence": r.opt_str("evidence"),
            "active": r.opt_bool("active").unwrap_or(true),
            "firing": firing_set.contains(&id),
            "hours": hours_for(r),
        }));
    }

    let mut categories_set: HashSet<String> = HashSet::new();
    for item in &rule_items {
        if let Some(c) = item.get("category").and_then(Value::as_str) {
            categories_set.insert(c.to_string());
        }
    }
    let mut ordered_categories: Vec<String> = CATEGORY_ORDER
        .iter()
        .filter(|c| categories_set.contains(**c))
        .map(|c| (*c).to_string())
        .collect();
    let mut rest: Vec<String> = categories_set
        .into_iter()
        .filter(|c| !CATEGORY_ORDER.contains(&c.as_str()))
        .collect();
    rest.sort();
    ordered_categories.extend(rest);

    let total_count = rule_items.len();
    let firing_count = rule_items
        .iter()
        .filter(|r| r.get("firing").and_then(Value::as_bool).unwrap_or(false))
        .count();
    Ok(json!({
        "rules": rule_items,
        "ordered_categories": ordered_categories,
        "firing_ids": firing_ids,
        "all_domains": all_domains,
        "total_count": total_count,
        "firing_count": firing_count,
    }))
}
