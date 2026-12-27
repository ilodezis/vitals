//! Raw VCF re-parse + end-to-end pharmacogenetics conflict rules
//! (ported from test_genetics_catalog.py).

mod common;

use serde_json::json;
use vitals_core::conflict_catalog;
use vitals_core::conflict_engine;
use vitals_core::conflict_registrations::register_all_resolvers;
use vitals_labs::genetics_service::{self, NewGeneticVariant, UpsertVariant};
use vitals_labs::genetics_vcf::{interpret, ParsedVariant};

#[tokio::test]
async fn reparse_raw_vcfs_populates_new_snps_and_clears_stale_marker() {
    let mut t = common::setup().await;
    let mut stale = NewGeneticVariant::new("CYP1A2");
    stale.rsid = Some("rs762551".into());
    stale.genotype = Some("A/A".into());
    stale.marker = Some("cyp1a2_slow_metabolizer".into());
    stale.source = "vcf_import".into();
    genetics_service::add_variant(&mut t.conn, stale)
        .await
        .unwrap();

    let variants = vec![
        vec!["rs762551".to_string(), "C".into(), "A".into(), "A/A".into()],
        vec![
            "rs4149056".to_string(),
            "T".into(),
            "C".into(),
            "T/C".into(),
        ],
        vec![
            "rs10830963".to_string(),
            "C".into(),
            "G".into(),
            "C/G".into(),
        ],
        vec![
            "rs999999999".to_string(),
            "A".into(),
            "G".into(),
            "A/G".into(),
        ],
    ];
    genetics_service::store_raw_vcf(&mut t.conn, Some("genome.vcf"), &variants, false)
        .await
        .unwrap();
    let stats = genetics_service::reparse_raw_vcfs(&mut t.conn, false)
        .await
        .unwrap();
    assert_eq!((stats.files, stats.imported, stats.markers), (1, 3, 2));

    let rows: std::collections::HashMap<String, _> = genetics_service::list_variants(&mut t.conn)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|v| v.rsid.clone().map(|r| (r, v)))
        .collect();
    assert!(rows["rs762551"].marker.is_none());
    assert_eq!(
        rows["rs4149056"].marker.as_deref(),
        Some("slco1b1_decreased_function")
    );
    assert_eq!(
        rows["rs10830963"].marker.as_deref(),
        Some("mtnr1b_melatonin_risk")
    );
}

fn pv(rsid: &str, r: &str, alt: &str, gt: &str) -> ParsedVariant {
    ParsedVariant::new(rsid, r, alt, gt)
}

#[tokio::test]
async fn new_genetics_conflict_rules_fire_end_to_end() {
    let mut t = common::setup().await;
    register_all_resolvers();
    conflict_catalog::sync_catalog(&mut t.conn).await.unwrap();

    for variant in [
        pv("rs6025", "C", "T", "C/T"),
        pv("rs4149056", "T", "C", "T/C"),
        pv("rs3892097", "C", "T", "C/T"),
        pv("rs10830963", "C", "G", "C/G"),
        pv("rs1805007", "C", "T", "C/T"),
        pv("rs738409", "C", "G", "C/G"),
    ] {
        let fields = interpret(&variant);
        let input = UpsertVariant::from_interpreted(&fields, "vcf_import", true);
        genetics_service::upsert_by_rsid(&mut t.conn, input)
            .await
            .unwrap();
    }

    // 1. Factor V Leiden + oral contraceptive -> hard_block
    let v_oc = conflict_engine::evaluate(
        &mut t.conn,
        "supplements",
        Some(json!({"key": "oral_contraceptive", "active": true})),
        false,
    )
    .await
    .unwrap();
    assert!(v_oc.iter().any(|v| {
        v.severity == "block" && v.message.to_lowercase().contains("тромбофилия")
    }));

    // 2. Factor V Leiden + HRT testosterone -> warn
    let v_hrt = conflict_engine::evaluate(
        &mut t.conn,
        "hrt",
        Some(json!({
            "compound_key": "testosterone_enanthate",
            "compound_class": "testosterone",
            "active": true
        })),
        false,
    )
    .await
    .unwrap();
    assert!(v_hrt.iter().any(|v| {
        v.severity == "warn" && v.message.to_lowercase().contains("тромбофилия")
    }));

    // 3. SLCO1B1*5 + statin -> warn
    let v_statin = conflict_engine::evaluate(
        &mut t.conn,
        "supplements",
        Some(json!({"key": "statin", "active": true})),
        false,
    )
    .await
    .unwrap();
    assert!(v_statin
        .iter()
        .any(|v| v.message.to_lowercase().contains("slco1b1")));

    // 4. CYP2D6*4 + HRT tamoxifen -> warn
    let v_tam = conflict_engine::evaluate(
        &mut t.conn,
        "hrt",
        Some(json!({
            "compound_key": "tamoxifen",
            "compound_class": "serm",
            "active": true
        })),
        false,
    )
    .await
    .unwrap();
    assert!(v_tam.iter().any(|v| {
        let m = v.message.to_lowercase();
        m.contains("cyp2d6") && m.contains("тамоксифен")
    }));

    // 5. MTNR1B + melatonin -> warn
    let v_mel = conflict_engine::evaluate(
        &mut t.conn,
        "supplements",
        Some(json!({"key": "melatonin", "active": true})),
        false,
    )
    .await
    .unwrap();
    assert!(v_mel
        .iter()
        .any(|v| v.message.to_lowercase().contains("mtnr1b")));

    // 6. MC1R + retinoid skincare -> warn
    let v_skin = conflict_engine::evaluate(
        &mut t.conn,
        "skincare",
        Some(json!({"retinoid": true})),
        false,
    )
    .await
    .unwrap();
    assert!(v_skin
        .iter()
        .any(|v| v.message.to_lowercase().contains("уф-чувствительность")));

    // 7. PNPLA3 + elevated ALT -> warn
    let v_alt = conflict_engine::evaluate(
        &mut t.conn,
        "labs",
        Some(json!({"marker": "АЛТ", "value": 55.0})),
        false,
    )
    .await
    .unwrap();
    assert!(v_alt
        .iter()
        .any(|v| v.message.to_lowercase().contains("pnpla3")));
}

#[tokio::test]
async fn collect_includes_only_explicit_related_links_and_respects_disabled_modules() {
    let mut t = common::setup().await;
    conflict_catalog::sync_catalog(&mut t.conn).await.unwrap();
    let now = vitals_core::timeutils::now_local();
    // Synthetic variant linked via conflict rule to active iron supplement & lab marker.
    t.conn
        .execute(
            "INSERT INTO genetic_variants (domain, source, gene, rsid, genotype, marker, impact_domain, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params!["genetics", "manual", "TEST1", "rs100001", "AA", "hemochromatosis_carrier", "health", now, now],
        )
        .await
        .unwrap();
    t.conn
        .execute(
            "INSERT INTO genetic_variants (domain, source, gene, rsid, genotype, marker, impact_domain, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params!["genetics", "manual", "TEST2", "rs100002", "GG", "", "health", now, now],
        )
        .await
        .unwrap();
    t.conn
        .execute(
            "INSERT INTO supplements (domain, source, name, \"key\", active) VALUES (?, ?, ?, ?, ?)",
            vitals_core::params!["supplements", "manual", "IronTest", "iron", true],
        )
        .await
        .unwrap();
    vitals_labs::labs_service::add_result(
        &mut t.conn,
        vitals_labs::labs_service::NewLabResult::new(
            jiff::civil::date(2026, 6, 10),
            "Ферритин",
            210.0,
        )
        .unit("ng/mL"),
    )
    .await
    .unwrap();

    let view = vitals_labs::genetics_service::collect(&mut t.conn)
        .await
        .unwrap();
    let variants = view["variants"].as_array().unwrap();
    let v1 = variants.iter().find(|v| v["gene"] == "TEST1").unwrap();
    let v2 = variants.iter().find(|v| v["gene"] == "TEST2").unwrap();
    let rel1 = v1["related"].as_array().unwrap();
    assert!(
        rel1.iter()
            .any(|r| r["kind"] == "supplement" && r["label"] == "IronTest"),
        "expected explicit supplement link, got {rel1:?}"
    );
    assert!(v2["related"].as_array().unwrap().is_empty());

    // Disabling supplements removes the supplement link.
    let mut disabled = std::collections::HashSet::new();
    disabled.insert("supplements".to_string());
    let filtered = vitals_labs::genetics_service::collect_with_disabled(&mut t.conn, &disabled)
        .await
        .unwrap();
    let f1 = filtered["variants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["gene"] == "TEST1")
        .unwrap();
    assert!(!f1["related"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["kind"] == "supplement"));
}
