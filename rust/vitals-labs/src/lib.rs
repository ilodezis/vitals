//! Labs & genetics domain crate: labs_service, genetics_service, genetics_vcf.

pub mod genetics_import;
pub mod genetics_service;
pub mod genetics_types;
pub mod genetics_vcf;
pub mod labs_alerts;
pub mod labs_catalog;
pub mod labs_collect;
pub mod labs_data;
pub mod labs_extract;
pub mod labs_ingest;
pub mod labs_logic;
pub mod labs_results;
pub mod labs_service;
pub mod labs_types;
pub mod models;
pub mod vision_support;

pub use genetics_service::{
    add_variant, collect as collect_genetics, delete_variant, list_variants,
    list_variants_filtered, resolve_variants, summary as genetics_summary, upsert_by_rsid,
};
pub use genetics_types::{NewGeneticVariant, ReparseStats, UpsertVariant, VcfImportResult};
pub use labs_service::{
    add_result, compute_flag, normalize_marker, refresh_alerts, resolve_latest,
};
