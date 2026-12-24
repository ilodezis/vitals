//! Ported from test_genetics_and_vcf.py.

mod common;

use serde_json::json;
use vitals_labs::genetics_service::{self, NewGeneticVariant, UpsertVariant};
use vitals_labs::genetics_vcf::{interpret, iter_parsed, parse_vcf_line, ParsedVariant};

fn pv(rsid: &str, r: &str, alt: &str, gt: &str) -> ParsedVariant {
    ParsedVariant::new(rsid, r, alt, gt)
}

#[tokio::test]
async fn add_and_resolver() {
    let mut t = common::setup().await;
    let mut input = NewGeneticVariant::new("HFE");
    input.rsid = Some("rs1800562".into());
    input.marker = Some("hemochromatosis_carrier".into());
    genetics_service::add_variant(&mut t.conn, input)
        .await
        .unwrap();
    let items = genetics_service::resolve_variants(&mut t.conn)
        .await
        .unwrap();
    assert!(items.contains(&json!({
        "marker": "hemochromatosis_carrier",
        "gene": "HFE",
        "genotype": null
    })));
}

#[tokio::test]
async fn resolver_skips_markerless() {
    let mut t = common::setup().await;
    let mut input = NewGeneticVariant::new("ACTN3");
    input.rsid = Some("rs1815739".into());
    genetics_service::add_variant(&mut t.conn, input)
        .await
        .unwrap();
    assert!(genetics_service::resolve_variants(&mut t.conn)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn upsert_by_rsid_updates() {
    let mut t = common::setup().await;
    let mut first = UpsertVariant::new("HFE", "rs1800562");
    first.genotype = Some("G/G".into());
    genetics_service::upsert_by_rsid(&mut t.conn, first)
        .await
        .unwrap();
    let mut second = UpsertVariant::new("HFE", "rs1800562");
    second.genotype = Some("A/G".into());
    genetics_service::upsert_by_rsid(&mut t.conn, second)
        .await
        .unwrap();
    let rows = genetics_service::list_variants(&mut t.conn).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].genotype.as_deref(), Some("A/G"));
}

#[tokio::test]
async fn duplicate_rsid_rejected() {
    let mut t = common::setup().await;
    let mut a = NewGeneticVariant::new("HFE");
    a.rsid = Some("rs1800562".into());
    genetics_service::add_variant(&mut t.conn, a.clone())
        .await
        .unwrap();
    assert!(genetics_service::add_variant(&mut t.conn, a).await.is_err());
}

#[tokio::test]
async fn null_rsid_rows_coexist() {
    let mut t = common::setup().await;
    genetics_service::add_variant(&mut t.conn, NewGeneticVariant::new("GeneA"))
        .await
        .unwrap();
    genetics_service::add_variant(&mut t.conn, NewGeneticVariant::new("GeneB"))
        .await
        .unwrap();
    let rows = genetics_service::list_variants(&mut t.conn).await.unwrap();
    assert_eq!(rows.len(), 2);
}

#[test]
fn parse_vcf_line_basic() {
    let line = "6\t26093141\trs1800562\tG\tA\t.\tPASS\t.\tGT\t0/1";
    let v = parse_vcf_line(line);
    assert_eq!(v, Some(pv("rs1800562", "G", "A", "G/A")));
}

#[test]
fn parse_vcf_line_skips_headers_and_no_rsid() {
    assert!(parse_vcf_line("##fileformat=VCFv4.2").is_none());
    assert!(parse_vcf_line("#CHROM\tPOS\tID").is_none());
    assert!(parse_vcf_line("6\t100\t.\tG\tA\t.\tPASS\t.\tGT\t0/1").is_none());
    assert!(parse_vcf_line("").is_none());
}

#[test]
fn parse_vcf_line_homozygous_alt() {
    let v = parse_vcf_line("6\t26091179\trs1799945\tC\tG\t.\tPASS\t.\tGT:DP\t1|1:30").unwrap();
    assert_eq!(v.genotype, "G/G");
}

#[test]
fn interpret_marks_carrier_when_alt_present() {
    let fields = interpret(&pv("rs1800562", "G", "A", "G/A"));
    assert_eq!(fields.gene, "HFE");
    assert_eq!(fields.marker.as_deref(), Some("hemochromatosis_carrier"));
}

#[test]
fn interpret_no_marker_when_homozygous_ref() {
    let fields = interpret(&pv("rs1800562", "G", "A", "G/G"));
    assert_eq!(fields.gene, "HFE");
    assert!(fields.marker.is_none());
}

#[test]
fn interpret_unknown_rsid_is_raw() {
    let fields = interpret(&pv("rs9999999", "A", "T", "A/T"));
    assert_eq!(
        fields.to_json_map(),
        json!({"gene": "unknown", "rsid": "rs9999999", "genotype": "A/T"})
            .as_object()
            .unwrap()
            .clone()
    );
}

#[test]
fn interpret_purely_informational_entry_has_no_marker() {
    let fields = interpret(&pv("rs602662", "G", "A", "G/A"));
    assert_eq!(fields.gene, "FUT2");
    assert!(fields.interpretation.is_some());
    assert!(fields.marker.is_none());
}

#[test]
fn interpret_g6pd_marker_when_alt_present() {
    let fields = interpret(&pv("rs1050828", "C", "T", "C/T"));
    assert_eq!(fields.marker.as_deref(), Some("g6pd_deficiency"));
}

#[test]
fn mthfr_zygosity_markers() {
    let hom_ref = interpret(&pv("rs1801133", "C", "T", "C/C"));
    assert_eq!(hom_ref.gene, "MTHFR");
    assert!(hom_ref.marker.is_none());
    assert_eq!(
        interpret(&pv("rs1801133", "C", "T", "C/T"))
            .marker
            .as_deref(),
        Some("mthfr_heterozygous")
    );
    assert_eq!(
        interpret(&pv("rs1801133", "C", "T", "T/T"))
            .marker
            .as_deref(),
        Some("mthfr_c677t_homozygous")
    );
}

#[test]
fn cyp1a2_and_comt_markers() {
    assert!(interpret(&pv("rs762551", "A", "C", "A/A")).marker.is_none());
    assert_eq!(
        interpret(&pv("rs762551", "A", "C", "A/C"))
            .marker
            .as_deref(),
        Some("cyp1a2_slow_metabolizer")
    );
    assert_eq!(
        interpret(&pv("rs762551", "A", "C", "C/C"))
            .marker
            .as_deref(),
        Some("cyp1a2_slow_metabolizer")
    );
    assert!(interpret(&pv("rs4680", "G", "A", "G/A")).marker.is_none());
    assert_eq!(
        interpret(&pv("rs4680", "G", "A", "A/A")).marker.as_deref(),
        Some("comt_slow_metabolizer")
    );
}

#[test]
fn iter_parsed_filters() {
    let lines = [
        "##header",
        "6\t1\trs1\tG\tA\t.\t.\t.\tGT\t0/1",
        "junk",
        "6\t2\t.\tG\tA\t.\t.\t.\tGT\t0/1",
    ];
    let parsed = iter_parsed(lines);
    assert_eq!(
        parsed.iter().map(|p| p.rsid.as_str()).collect::<Vec<_>>(),
        vec!["rs1"]
    );
}
