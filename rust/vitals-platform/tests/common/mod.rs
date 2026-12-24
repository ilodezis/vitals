//! Shared test setup: one in-memory SQLite database per test, migrated, plus
//! module-map helpers.

#![allow(dead_code)]

use std::collections::BTreeMap;

use vitals_core::db::{Conn, Db};
use vitals_settings::modules_service::{EnabledModules, MODULE_REGISTRY};

pub struct TestEnv {
    pub db: Db,
    pub conn: Conn,
}

pub async fn setup() -> TestEnv {
    // Fast bcrypt in tests (same switch the Python suite uses).
    std::env::set_var("VITALS_TESTING", "1");
    let db = Db::connect_memory().await.expect("sqlite memory");
    vitals_core::migrate::migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("conn");
    TestEnv { db, conn }
}

pub fn all_on() -> EnabledModules {
    MODULE_REGISTRY
        .iter()
        .map(|spec| (spec.key.to_string(), true))
        .collect::<BTreeMap<_, _>>()
}

pub fn all_off() -> EnabledModules {
    BTreeMap::new()
}

pub fn modules_with(overrides: &[(&str, bool)]) -> EnabledModules {
    let mut map = all_on();
    for (key, value) in overrides {
        map.insert((*key).to_string(), *value);
    }
    map
}

pub async fn seed_weight(conn: &mut Conn, date: jiff::civil::Date, kg: f64) {
    vitals_weight::weight_service::log_weight(conn, date, kg, "manual", None, None, false)
        .await
        .expect("weight");
}
