//! Public types for the genetics service.

use serde::{Deserialize, Serialize};

/// Insert/update payload for a manually created genetic variant.
#[derive(Debug, Clone)]
pub struct NewGeneticVariant {
    pub gene: String,
    pub rsid: Option<String>,
    pub genotype: Option<String>,
    pub marker: Option<String>,
    pub impact: Option<String>,
    pub impact_domain: Option<String>,
    pub interpretation: Option<String>,
    pub action_notes: Option<String>,
    pub source: String,
}

impl NewGeneticVariant {
    pub fn new(gene: impl Into<String>) -> Self {
        Self {
            gene: gene.into(),
            rsid: None,
            genotype: None,
            marker: None,
            impact: None,
            impact_domain: None,
            interpretation: None,
            action_notes: None,
            source: "manual".to_string(),
        }
    }
}

/// Payload for `upsert_by_rsid`.
#[derive(Debug, Clone)]
pub struct UpsertVariant {
    pub gene: String,
    pub rsid: String,
    pub genotype: Option<String>,
    pub marker: Option<String>,
    pub impact: Option<String>,
    pub impact_domain: Option<String>,
    pub interpretation: Option<String>,
    pub action_notes: Option<String>,
    pub source: String,
    pub replace_marker: bool,
}

impl UpsertVariant {
    pub fn new(gene: impl Into<String>, rsid: impl Into<String>) -> Self {
        Self {
            gene: gene.into(),
            rsid: rsid.into(),
            genotype: None,
            marker: None,
            impact: None,
            impact_domain: None,
            interpretation: None,
            action_notes: None,
            source: "vcf_import".to_string(),
            replace_marker: false,
        }
    }

    pub fn from_interpreted(
        fields: &crate::genetics_vcf::InterpretedVariant,
        source: &str,
        replace_marker: bool,
    ) -> Self {
        Self {
            gene: fields.gene.clone(),
            rsid: fields.rsid.clone(),
            genotype: Some(fields.genotype.clone()),
            marker: fields.marker.clone(),
            impact: fields.impact.clone(),
            impact_domain: fields.impact_domain.clone(),
            interpretation: fields.interpretation.clone(),
            action_notes: fields.action_notes.clone(),
            source: source.to_string(),
            replace_marker,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReparseStats {
    pub files: usize,
    pub imported: usize,
    pub markers: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VcfImportResult {
    pub ok: bool,
    pub imported: usize,
    pub markers: usize,
    pub truncated: bool,
}
