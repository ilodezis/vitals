//! Ported from test_genetics_catalog.py: catalog integrity + strand/zygosity.

mod common;

use serde_json::Value;
use vitals_labs::genetics_vcf::{
    interpret, interpretations, load_snp_catalog, parse_vcf_line, validate_snp_catalog,
    ParsedVariant,
};

fn pv(rsid: &str, r: &str, alt: &str, gt: &str) -> ParsedVariant {
    ParsedVariant::new(rsid, r, alt, gt)
}

#[test]
fn snp_catalog_loads_and_meets_scale_and_schema() {
    let catalog = load_snp_catalog();
    assert_eq!(catalog.len(), 217);
    assert!(catalog.len() >= 200);
    assert_eq!(catalog.len(), interpretations().len());
    for (rsid, entry) in catalog {
        assert!(rsid.starts_with("rs") && rsid[2..].chars().all(|c| c.is_ascii_digit()));
        assert!(entry.gene.chars().count() <= 64);
        assert!(entry.impact.chars().count() <= 128);
        assert!(["A", "B", "C"].contains(&entry.evidence.as_str()));
        assert!(!entry.source.trim().is_empty());
    }
}

fn collect_markers(condition: &Value, required: &mut std::collections::HashSet<String>) {
    match condition {
        Value::Object(map) => {
            if let Some(Value::String(marker)) = map.get("marker") {
                required.insert(marker.clone());
            }
            for v in map.values() {
                collect_markers(v, required);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_markers(item, required);
            }
        }
        _ => {}
    }
}

#[test]
fn every_genetics_conflict_rule_marker_is_emitted_by_snp_catalog() {
    let mut emitted = std::collections::HashSet::new();
    for entry in load_snp_catalog().values() {
        if let Some(marker) = &entry.marker {
            emitted.insert(marker.clone());
        }
        if let Some(by_copies) = &entry.marker_by_effect_copies {
            for slug in by_copies.values() {
                emitted.insert(slug.clone());
            }
        }
    }
    let mut required = std::collections::HashSet::new();
    let rules = vitals_core::conflict_catalog::load_rule_catalog().expect("rules load");
    for rule in rules {
        if rule.get("domain_a").and_then(|v| v.as_str()) == Some("genetics") {
            if let Some(cond) = rule.get("condition_a") {
                collect_markers(cond, &mut required);
            }
        }
        if rule.get("domain_b").and_then(|v| v.as_str()) == Some("genetics") {
            if let Some(cond) = rule.get("condition_b") {
                collect_markers(cond, &mut required);
            }
        }
    }
    assert!(
        !required.is_empty(),
        "expected genetics rules in conflict_rules.yaml"
    );
    let missing: Vec<&String> = required.difference(&emitted).collect();
    assert!(
        missing.is_empty(),
        "Dead genetics conflict markers never emitted by SNP catalog: {missing:?}"
    );
}

#[test]
fn validate_snp_catalog_rejects_bad_entries() {
    let bad_key = "notrs:\n  gene: X\n";
    assert!(validate_snp_catalog(bad_key).is_err());
    let missing = "rs1:\n  gene: X\n";
    assert!(validate_snp_catalog(missing).is_err());
    let both = "rs1:\n  gene: X\n  chrom: '1'\n  strand: '+'\n  ref_grch38: A\n  effect_allele: G\n  category: c\n  impact_domain: supplements\n  evidence: A\n  source: s\n  impact: i\n  interpretation: t\n  action_notes: a\n  marker: m\n  marker_on: any\n  marker_by_effect_copies:\n    1: m\n";
    assert!(validate_snp_catalog(both).is_err());
}

#[test]
fn validate_snp_catalog_yaml_edge_cases() {
    // Empty/null YAML produces an empty catalog.
    assert!(validate_snp_catalog("").unwrap().is_empty());
    assert!(validate_snp_catalog("null\n").unwrap().is_empty());
    assert!(validate_snp_catalog("# comment only\n").unwrap().is_empty());

    // Non-mapping top-level and syntax errors return descriptive errors.
    let err = validate_snp_catalog("- rs1\n- rs2\n").unwrap_err();
    assert!(
        err.contains("top-level object must be a mapping"),
        "err={err}"
    );
    let err = validate_snp_catalog("rs1: [unclosed").unwrap_err();
    assert!(err.contains("invalid YAML"), "err={err}");

    // Non-mapping entry and explicit null required field are rejected.
    let err = validate_snp_catalog("rs1: 123\n").unwrap_err();
    assert!(err.contains("is not a mapping"), "err={err}");
    let err = validate_snp_catalog(
        "rs1:\n  gene: null\n  chrom: '1'\n  strand: +\n  ref_grch38: A\n  effect_allele: G\n  category: c\n  impact_domain: supplements\n  evidence: A\n  source: s\n  impact: i\n  interpretation: t\n  action_notes: a\n",
    )
    .unwrap_err();
    assert!(err.contains("missing required keys"), "err={err}");

    // Integer copy-count keys (1, 2) work; out-of-range (3) and non-integer keys fail.
    let valid_copies = "rs1:\n  gene: APOE\n  chrom: '19'\n  strand: +\n  ref_grch38: T\n  effect_allele: C\n  category: lipids\n  impact_domain: labs\n  evidence: A\n  source: s\n  impact: i\n  interpretation: t\n  action_notes: a\n  marker_by_effect_copies:\n    1: apoe_het\n    2: apoe_hom\n";
    let parsed = validate_snp_catalog(valid_copies).unwrap();
    let entry = parsed.get("rs1").unwrap();
    assert_eq!(entry.strand, "+");
    let by_copies = entry.marker_by_effect_copies.as_ref().unwrap();
    assert_eq!(by_copies.get(&1).map(String::as_str), Some("apoe_het"));
    assert_eq!(by_copies.get(&2).map(String::as_str), Some("apoe_hom"));

    let bad_copy_range = "rs1:\n  gene: APOE\n  chrom: '19'\n  strand: '-'\n  ref_grch38: T\n  effect_allele: C\n  category: lipids\n  impact_domain: labs\n  evidence: A\n  source: s\n  impact: i\n  interpretation: t\n  action_notes: a\n  marker_by_effect_copies:\n    3: invalid_count\n";
    let err = validate_snp_catalog(bad_copy_range).unwrap_err();
    assert!(err.contains("invalid copy count key 3"), "err={err}");

    let bad_copy_key = "rs1:\n  gene: APOE\n  chrom: '19'\n  strand: '-'\n  ref_grch38: T\n  effect_allele: C\n  category: lipids\n  impact_domain: labs\n  evidence: A\n  source: s\n  impact: i\n  interpretation: t\n  action_notes: a\n  marker_by_effect_copies:\n    two: invalid_key\n";
    let err = validate_snp_catalog(bad_copy_key).unwrap_err();
    assert!(err.contains("invalid copy count key"), "err={err}");
}

#[test]
fn cyp1a2_handles_both_orientations() {
    let cases = [
        ("C", "A", "A/A", None),
        ("C", "A", "C/A", Some("cyp1a2_slow_metabolizer")),
        ("C", "A", "C/C", Some("cyp1a2_slow_metabolizer")),
        ("A", "C", "A/A", None),
        ("A", "C", "A/C", Some("cyp1a2_slow_metabolizer")),
        ("A", "C", "C/C", Some("cyp1a2_slow_metabolizer")),
    ];
    for (r, alt, gt, expected) in cases {
        let fields = interpret(&pv("rs762551", r, alt, gt));
        assert_eq!(
            fields.marker.as_deref(),
            expected,
            "ref={r} alt={alt} gt={gt}"
        );
    }
}

#[test]
fn factor_v_leiden_invariant_across_ref_flip() {
    let cases = [
        ("T", "C", "C/C", None),
        ("T", "C", "T/C", Some("factor_v_leiden")),
        ("T", "C", "T/T", Some("factor_v_leiden")),
        ("C", "T", "C/C", None),
        ("C", "T", "C/T", Some("factor_v_leiden")),
        ("C", "T", "T/T", Some("factor_v_leiden")),
    ];
    for (r, alt, gt, expected) in cases {
        let fields = interpret(&pv("rs6025", r, alt, gt));
        assert_eq!(fields.gene, "F5");
        assert_eq!(
            fields.marker.as_deref(),
            expected,
            "ref={r} alt={alt} gt={gt}"
        );
    }
}

#[test]
fn mthfr_handles_genomic_and_coding_strand() {
    let cases = [
        ("G", "A", "G/G", None),
        ("G", "A", "G/A", Some("mthfr_heterozygous")),
        ("G", "A", "A/A", Some("mthfr_c677t_homozygous")),
        ("C", "T", "C/C", None),
        ("C", "T", "C/T", Some("mthfr_heterozygous")),
        ("C", "T", "T/T", Some("mthfr_c677t_homozygous")),
    ];
    for (r, alt, gt, expected) in cases {
        let fields = interpret(&pv("rs1801133", r, alt, gt));
        assert_eq!(
            fields.marker.as_deref(),
            expected,
            "ref={r} alt={alt} gt={gt}"
        );
    }
}

#[test]
fn multiallelic_benign_third_allele_does_not_trigger_hfe_marker() {
    assert!(interpret(&pv("rs1799945", "C", "G,T", "C/T"))
        .marker
        .is_none());
    assert_eq!(
        interpret(&pv("rs1799945", "C", "G,T", "C/G"))
            .marker
            .as_deref(),
        Some("hemochromatosis_carrier")
    );
}

#[test]
fn chrx_hemizygous_male_g6pd_calls() {
    let v_aff = parse_vcf_line("X\t154536002\trs1050828\tC\tT\t.\tPASS\t.\tGT\t1").unwrap();
    let v_ref = parse_vcf_line("X\t154536002\trs1050828\tC\tT\t.\tPASS\t.\tGT\t0").unwrap();
    assert_eq!(v_aff.genotype, "T");
    assert_eq!(v_ref.genotype, "C");
    assert_eq!(interpret(&v_aff).marker.as_deref(), Some("g6pd_deficiency"));
    assert!(interpret(&v_ref).marker.is_none());
}

#[test]
fn missing_genotype_never_stamps_marker() {
    let fields = interpret(&pv("rs1800562", "G", "A", "./."));
    assert_eq!(fields.gene, "HFE");
    assert!(fields.marker.is_none());
}

#[test]
fn zygosity_specific_markers_across_new_panels() {
    assert!(interpret(&pv("rs429358", "T", "C", "T/T")).marker.is_none());
    assert_eq!(
        interpret(&pv("rs429358", "T", "C", "T/C"))
            .marker
            .as_deref(),
        Some("apoe_e3e4")
    );
    assert_eq!(
        interpret(&pv("rs429358", "T", "C", "C/C"))
            .marker
            .as_deref(),
        Some("apoe_e4_homozygous")
    );
    assert!(interpret(&pv("rs601338", "G", "A", "G/A")).marker.is_none());
    assert_eq!(
        interpret(&pv("rs601338", "G", "A", "A/A"))
            .marker
            .as_deref(),
        Some("fut2_nonsecretor")
    );
    assert!(interpret(&pv("rs4988235", "G", "A", "G/A"))
        .marker
        .is_none());
    assert_eq!(
        interpret(&pv("rs4988235", "G", "A", "G/G"))
            .marker
            .as_deref(),
        Some("lactase_nonpersistence")
    );
    assert!(interpret(&pv("rs887829", "C", "T", "C/T")).marker.is_none());
    assert_eq!(
        interpret(&pv("rs887829", "C", "T", "T/T"))
            .marker
            .as_deref(),
        Some("ugt1a1_gilbert_variant")
    );
    assert_eq!(
        interpret(&pv("rs10830963", "C", "G", "C/G"))
            .marker
            .as_deref(),
        Some("mtnr1b_melatonin_risk")
    );
    assert_eq!(
        interpret(&pv("rs4149056", "T", "C", "T/C"))
            .marker
            .as_deref(),
        Some("slco1b1_decreased_function")
    );
    assert_eq!(
        interpret(&pv("rs738409", "C", "G", "C/G"))
            .marker
            .as_deref(),
        Some("pnpla3_i148m_risk")
    );
}

#[test]
fn variant_result_struct_helpers() {
    let v = pv("rs429358", "T", "C", "T/C");
    assert_eq!(v.ref_field(), "T");
    assert_eq!(
        interpret(&v)
            .to_json_map()
            .get("gene")
            .and_then(|x| x.as_str()),
        Some("APOE")
    );
}
