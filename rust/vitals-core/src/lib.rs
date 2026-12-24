//! Vitals core: configuration, enums, time helpers, database layer, schema,
//! i18n, conflict engine and analytics.

pub mod alerts_service;
pub mod analytics;
pub mod body_metrics;
pub mod config;
pub mod conflict_catalog;
pub mod conflict_engine;
pub mod conflict_registrations;
pub mod db;
pub mod dotenv;
pub mod enums;
pub mod errors;
pub mod i18n;
pub mod migrate;
pub mod progression;
pub mod raw_payload_service;
pub mod runtime_settings;
pub mod timeutils;

pub use db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
pub use errors::{ConflictViolation, CoreError, CoreResult};

pub fn init_dotenv() {
    let _ = dotenv::load_dotenv();
}

#[macro_export]
macro_rules! params {
    ($($x:expr),* $(,)?) => {
        vec![$( $crate::db::SqlVal::from($x) ),*]
    };
}
