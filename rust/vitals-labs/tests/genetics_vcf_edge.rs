//! Synthetic VCF edge cases and the 50k raw-variant cap.

mod common;

use vitals_core::db::DbRowHelpers;
use vitals_labs::genetics_import::import_vcf;
use vitals_labs::genetics_service::MAX_RAW_VARIANTS;
use vitals_labs::genetics_vcf::{extract_gt_alleles, interpret, parse_vcf_line, ParsedVariant};

#[test]
fn skips_comments_headers_blanks_and_short_lines() {
    assert!(parse_vcf_line("##contig=<ID=1>").is_none());
    assert!(
        parse_vcf_line("#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE").is_none()
    );
    assert!(parse_vcf_line("   ").is_none());
    assert!(parse_vcf_line("1\t100\trs1\tA\tG\t.\tPASS\t.").is_none());
    assert!(parse_vcf_line("1\t100\trs1\tA\tG\t.\tPASS\t.\tDP\t10").is_none());
}

#[test]
fn parses_first_sample_only_and_gt_not_first_field() {
    let line = "1\t100\tRS123\tA\tG\t.\tPASS\t.\tDP:GT\t30:0/1\t99:1/1";
    let v = parse_vcf_line(line).unwrap();
    assert_eq!(v, ParsedVariant::new("rs123", "A", "G", "A/G"));

    let line2 = "1\t100\trs124\tA\tG\t.\tPASS\t.\tGT\t1|1";
    assert_eq!(parse_vcf_line(line2).unwrap().genotype, "G/G");
}

#[test]
fn missing_and_multiallelic_genotypes() {
    let missing = parse_vcf_line("1\t1\trs1\tG\tA\t.\tPASS\t.\tGT\t./.").unwrap();
    assert_eq!(missing.genotype, "./.");
    assert!(interpret(&missing).marker.is_none() || interpret(&missing).gene == "unknown");

    let partial = parse_vcf_line("1\t1\trs1\tG\tA\t.\tPASS\t.\tGT\t0/.").unwrap();
    assert_eq!(partial.genotype, "G/.");

    let no_alt = parse_vcf_line("1\t1\trs1\tG\t.\t.\tPASS\t.\tGT\t0/1").unwrap();
    assert_eq!(no_alt.alt, ".");
    assert_eq!(no_alt.genotype, "G/.");

    let multi = parse_vcf_line("1\t1\trs1799945\tC\tG,T\t.\tPASS\t.\tGT\t0/2").unwrap();
    assert_eq!(multi.alt, "G,T");
    assert_eq!(multi.genotype, "C/T");
    assert!(interpret(&multi).marker.is_none());
    assert_eq!(interpret(&multi).gene, "HFE");
}

#[test]
fn extract_gt_alleles_helpers() {
    assert_eq!(extract_gt_alleles("G/A"), vec!["G", "A"]);
    assert_eq!(extract_gt_alleles("g|a"), vec!["G", "A"]);
    assert_eq!(extract_gt_alleles("T"), vec!["T"]);
    assert_eq!(extract_gt_alleles("CT"), vec!["C", "T"]);
    assert_eq!(extract_gt_alleles("./."), Vec::<String>::new());
    assert_eq!(extract_gt_alleles(""), Vec::<String>::new());
}

#[tokio::test]
async fn vcf_above_50k_limit_is_truncated_but_imported() {
    assert_eq!(MAX_RAW_VARIANTS, 50_000);
    let mut vcf = String::from(
        "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE\n",
    );
    for i in 0..50_001u32 {
        vcf.push_str(&format!(
            "1\t{}\trs{}\tA\tG\t.\tPASS\t.\tGT\t0/1\n",
            1000 + i,
            900_000_000 + i
        ));
    }
    let mut t = common::setup().await;
    let res = import_vcf(&mut t.conn, Some("big.vcf"), &vcf, false)
        .await
        .unwrap();
    assert!(res.truncated);
    assert_eq!(res.imported, 0);
    let row = t
        .conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE domain = ? AND source = ?",
            vitals_core::params!["genetics", "vcf_import"],
        )
        .await
        .unwrap()
        .unwrap();
    let payload = row.json("payload").unwrap();
    assert_eq!(payload["truncated"], true);
    assert_eq!(payload["variants"].as_array().unwrap().len(), 50_000);
}
