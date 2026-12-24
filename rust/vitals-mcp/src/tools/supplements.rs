//! MCP tool handlers for `supplements` and the genetics tools that live in the
//! same module: `get_supplements_catalog`, `save_supplement`,
//! `get_genetics_snps`, `upsert_genetic_variant`
//! (ported from `web/routers/mcp/supplements.py`).

use serde_json::{json, Map, Value};
use std::sync::Arc;

use vitals_care::supplements_service::{self, Supplement, SupplementInput};
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_labs::genetics_service::{self, UpsertVariant};
use vitals_labs::models::GeneticVariant;
use vitals_runtime::AppState;

use super::common::{
    arg_value, ensure_module_enabled, opt_bool, opt_i64, opt_str, parse_limit, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_supplements_catalog" => Some(get_supplements_catalog(state).await),
        "save_supplement" => Some(save_supplement(args, state).await),
        "get_genetics_snps" => Some(get_genetics_snps(args, state).await),
        "upsert_genetic_variant" => Some(upsert_genetic_variant(args, state).await),
        _ => None,
    }
}

// ── serialization (mirrors `_core.serialize_row`: null stripping, no noise) ──

fn serialize_variant(v: &GeneticVariant) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(v.id));
    m.insert("source".into(), json!(v.source));
    m.insert("gene".into(), json!(v.gene));
    if let Some(x) = &v.rsid {
        m.insert("rsid".into(), json!(x));
    }
    if let Some(x) = &v.genotype {
        m.insert("genotype".into(), json!(x));
    }
    if let Some(x) = &v.marker {
        m.insert("marker".into(), json!(x));
    }
    if let Some(x) = &v.impact {
        m.insert("impact".into(), json!(x));
    }
    if let Some(x) = &v.impact_domain {
        m.insert("impact_domain".into(), json!(x));
    }
    if let Some(x) = &v.interpretation {
        m.insert("interpretation".into(), json!(x));
    }
    if let Some(x) = &v.action_notes {
        m.insert("action_notes".into(), json!(x));
    }
    Value::Object(m)
}

fn serialize_supplement(s: &Supplement) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(s.id));
    m.insert("source".into(), json!(s.source));
    m.insert("name".into(), json!(s.name));
    m.insert("key".into(), json!(s.key));
    if let Some(x) = &s.dose {
        m.insert("dose".into(), json!(x));
    }
    if let Some(x) = &s.timing {
        m.insert("timing".into(), json!(x));
    }
    if let Some(x) = &s.evidence {
        m.insert("evidence".into(), json!(x));
    }
    m.insert("active".into(), json!(s.active));
    if let Some(x) = &s.contraindications {
        m.insert("contraindications".into(), json!(x));
    }
    if let Some(x) = &s.note {
        m.insert("note".into(), json!(x));
    }
    Value::Object(m)
}

async fn acquire(state: &Arc<AppState>) -> Result<Conn, ToolOutcome> {
    state.db.acquire().await.map_err(core_error_outcome)
}

// ── supplements ──────────────────────────────────────────────────────────────

async fn get_supplements_catalog(state: &Arc<AppState>) -> ToolOutcome {
    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    let mut supps = match supplements_service::list_supplements(&mut conn, false).await {
        Ok(rows) => rows,
        Err(e) => return core_error_outcome(e),
    };
    supps.sort_by(|a, b| a.name.cmp(&b.name));
    let history = match supplements_service::periods_by_supplement(&mut conn, None).await {
        Ok(h) => h,
        Err(e) => return core_error_outcome(e),
    };
    let mut out = Vec::with_capacity(supps.len());
    for s in &supps {
        let periods = history
            .get(&s.id)
            .map(|list| supplements_service::periods_view(list))
            .unwrap_or_default();
        let mut map = match serialize_supplement(s) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        map.insert("periods".into(), Value::Array(periods));
        out.push(Value::Object(map));
    }
    ToolOutcome::Value(Value::Array(out))
}

async fn save_supplement(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(outcome) = ensure_module_enabled(state, "supplements").await {
        return outcome;
    }
    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };

    let record_id = match opt_i64(args, "record_id") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let name = match opt_str(args, "name") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let key = match opt_str(args, "key") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let dose = match opt_str(args, "dose") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let timing = match opt_str(args, "timing") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let evidence = match opt_str(args, "evidence") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let active = match opt_bool(args, "active") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let contraindications = match opt_str(args, "contraindications") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let note = match opt_str(args, "note") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let override_conflict = match opt_bool(args, "override") {
        Ok(v) => v.unwrap_or(false),
        Err(outcome) => return outcome,
    };

    let Some(supplement_id) = record_id else {
        let Some(name) = name else {
            return ToolOutcome::Value(json!({"error": "save_supplement needs: name"}));
        };
        let input = SupplementInput {
            name,
            key,
            dose,
            timing,
            evidence,
            active: active.unwrap_or(true),
            contraindications,
            note,
            override_conflict,
            source: "mcp".to_string(),
        };
        if let Err(e) = conn.begin().await {
            return core_error_outcome(e);
        }
        let row = match supplements_service::add_supplement(&mut conn, &input).await {
            Ok(row) => row,
            Err(e) => {
                let _ = conn.rollback().await;
                return core_error_outcome(e);
            }
        };
        if let Err(e) = conn.commit().await {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
        return ToolOutcome::Value(serialize_supplement(&row));
    };

    let only_active = active.is_some()
        && name.is_none()
        && key.is_none()
        && dose.is_none()
        && timing.is_none()
        && evidence.is_none()
        && contraindications.is_none()
        && note.is_none();
    if only_active {
        let active_value = active.unwrap_or(true);
        if let Err(e) = conn.begin().await {
            return core_error_outcome(e);
        }
        let row = match supplements_service::set_active(
            &mut conn,
            supplement_id,
            active_value,
            override_conflict,
            "mcp",
        )
        .await
        {
            Ok(row) => row,
            Err(e) => {
                let _ = conn.rollback().await;
                return core_error_outcome(e);
            }
        };
        let Some(row) = row else {
            let _ = conn.rollback().await;
            return ToolOutcome::Value(json!({
                "error": format!("Supplement {supplement_id} not found")
            }));
        };
        if let Err(e) = conn.commit().await {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
        return ToolOutcome::Value(serialize_supplement(&row));
    }

    // Partial update: omitted fields keep the stored value, including `key`.
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let existing = match supplements_service::get_supplement(&mut conn, supplement_id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let Some(existing) = existing else {
        let _ = conn.rollback().await;
        return ToolOutcome::Value(json!({
            "error": format!("Supplement {supplement_id} not found")
        }));
    };
    let input = SupplementInput {
        name: name.unwrap_or(existing.name),
        key: key.or(Some(existing.key)),
        dose: dose.or(existing.dose),
        timing: timing.or(existing.timing),
        evidence: evidence.or(existing.evidence),
        active: active.unwrap_or(existing.active),
        contraindications: contraindications.or(existing.contraindications),
        note: note.or(existing.note),
        override_conflict,
        source: "mcp".to_string(),
    };
    let row = match supplements_service::update_supplement(&mut conn, supplement_id, &input).await {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let Some(row) = row else {
        let _ = conn.rollback().await;
        return ToolOutcome::Value(json!({
            "error": format!("Supplement {supplement_id} not found")
        }));
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_supplement(&row))
}

// ── genetics ─────────────────────────────────────────────────────────────────

async fn get_genetics_snps(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let gene = match opt_str(args, "gene") {
        Ok(Some(s)) if !s.is_empty() => Some(s),
        Ok(_) => None,
        Err(o) => return o,
    };
    let rsid = match opt_str(args, "rsid") {
        Ok(Some(s)) if !s.is_empty() => Some(s),
        Ok(_) => None,
        Err(o) => return o,
    };
    let limit = match parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT) {
        Ok(n) => n,
        Err(o) => return o,
    };
    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    let variants = match genetics_service::list_variants_filtered(
        &mut conn,
        gene.as_deref(),
        rsid.as_deref(),
        limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => return core_error_outcome(e),
    };
    let out: Vec<Value> = variants.iter().map(serialize_variant).collect();
    ToolOutcome::Value(Value::Array(out))
}

async fn upsert_genetic_variant(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(outcome) = ensure_module_enabled(state, "genetics").await {
        return outcome;
    }
    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    let gene = match arg_value(args, "gene") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return ToolOutcome::validation("gene: Input should be a valid string"),
        None => return ToolOutcome::validation("gene: Field required"),
    };
    let rsid = match arg_value(args, "rsid") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return ToolOutcome::validation("rsid: Input should be a valid string"),
        None => return ToolOutcome::validation("rsid: Field required"),
    };
    let mut genotype = match opt_str(args, "genotype") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let marker = match opt_str(args, "marker") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let impact = match opt_str(args, "impact") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let impact_domain = match opt_str(args, "impact_domain") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let interpretation = match opt_str(args, "interpretation") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let action_notes = match opt_str(args, "action_notes") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };

    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    // upsert_by_rsid replaces the genotype unconditionally; a conversation
    // adding only an interpretation must not blank the imported genotype.
    if genotype.is_none() {
        match conn
            .query_one(
                "SELECT genotype FROM genetic_variants WHERE rsid = ? LIMIT 1",
                vitals_core::params![rsid.as_str()],
            )
            .await
        {
            Ok(Some(row)) => genotype = row.opt_str("genotype"),
            Ok(None) => {}
            Err(e) => {
                let _ = conn.rollback().await;
                return core_error_outcome(e);
            }
        }
    }
    let input = UpsertVariant {
        gene,
        rsid,
        genotype,
        marker,
        impact,
        impact_domain,
        interpretation,
        action_notes,
        source: "mcp".to_string(),
        replace_marker: false,
    };
    let row = match genetics_service::upsert_by_rsid(&mut conn, input).await {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_variant(&row))
}
