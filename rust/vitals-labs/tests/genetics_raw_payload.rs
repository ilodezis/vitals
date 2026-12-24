//! Ported from test_genetics_raw_payload.py (service-level VCF import flow).

mod common;

use serde_json::json;
use vitals_core::db::DbRowHelpers;
use vitals_labs::genetics_import::{import_vcf, import_vcf_with_cap};

const VCF: &str = "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE\n6\t26093141\trs1800562\tG\tA\t.\tPASS\t.\tGT\t0/1\n6\t100\t.\tG\tA\t.\tPASS\t.\tGT\t0/1\n1\t200\trs9999999\tA\tT\t.\tPASS\t.\tGT\t0/1\n";

async fn raw_rows(conn: &mut vitals_core::db::Conn) -> Vec<vitals_core::db::DbRow> {
    conn.query_all(
        "SELECT * FROM raw_payloads WHERE domain = ?",
        vitals_core::params!["genetics"],
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn import_stores_parsed_variants() {
    let mut t = common::setup().await;
    let res = import_vcf(&mut t.conn, Some("genome.vcf"), VCF, false)
        .await
        .unwrap();
    assert!(res.ok);
    let rows = raw_rows(&mut t.conn).await;
    assert_eq!(rows.len(), 1);
    let raw = &rows[0];
    assert_eq!(raw.str("source").as_deref(), Some("vcf_import"));
    let ext_id = raw.opt_str("external_id").unwrap_or_default();
    assert!(
        ext_id.starts_with("genome.vcf:"),
        "expected hashed external_id, got {ext_id}"
    );
    let payload = raw.json("payload").unwrap();
    assert_eq!(payload["truncated"], json!(false));
    assert_eq!(
        payload["variants"],
        json!([
            ["rs1800562", "G", "A", "G/A"],
            ["rs9999999", "A", "T", "A/T"]
        ])
    );
    // Curated variant created, unknown rsID raw only.
    let variants = vitals_labs::genetics_service::list_variants(&mut t.conn)
        .await
        .unwrap();
    assert_eq!(variants.len(), 1);
    assert_eq!(variants[0].rsid.as_deref(), Some("rs1800562"));
    assert_eq!(
        variants[0].marker.as_deref(),
        Some("hemochromatosis_carrier")
    );
}

#[tokio::test]
async fn reimport_refreshes_single_row() {
    let mut t = common::setup().await;
    import_vcf(&mut t.conn, Some("genome.vcf"), VCF, false)
        .await
        .unwrap();
    import_vcf(&mut t.conn, Some("genome.vcf"), VCF, false)
        .await
        .unwrap();
    assert_eq!(raw_rows(&mut t.conn).await.len(), 1);
}

#[tokio::test]
async fn header_only_vcf_stores_nothing() {
    let mut t = common::setup().await;
    import_vcf(
        &mut t.conn,
        Some("header.vcf"),
        "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\n",
        false,
    )
    .await
    .unwrap();
    assert!(raw_rows(&mut t.conn).await.is_empty());
}

#[tokio::test]
async fn payload_capped() {
    let mut t = common::setup().await;
    let res = import_vcf_with_cap(&mut t.conn, Some("genome.vcf"), VCF, false, 1)
        .await
        .unwrap();
    assert!(res.truncated);
    assert_eq!(res.imported, 1);
    let rows = raw_rows(&mut t.conn).await;
    let raw = &rows[0];
    let payload = raw.json("payload").unwrap();
    assert_eq!(payload["truncated"], json!(true));
    assert_eq!(payload["variants"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn only_interpreted_filters_markerless_curated_rows() {
    let mut t = common::setup().await;
    // rs602662 (FUT2) is curated and informational only (no marker).
    let vcf = "##fileformat=VCFv4.2\n1\t1\trs602662\tG\tA\t.\tPASS\t.\tGT\t0/1\n";
    let res = import_vcf(&mut t.conn, Some("fut2.vcf"), vcf, true)
        .await
        .unwrap();
    assert_eq!(res.imported, 0);
    assert_eq!(res.markers, 0);
    assert!(vitals_labs::genetics_service::list_variants(&mut t.conn)
        .await
        .unwrap()
        .is_empty());
    // Raw snapshot still kept.
    assert_eq!(raw_rows(&mut t.conn).await.len(), 1);
}
