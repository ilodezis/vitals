//! Shared test helper: fresh migrated in-memory SQLite per test.
#![allow(dead_code)]

use vitals_core::db::{Conn, Db};
use vitals_core::migrate::migrate;

pub struct TestDb {
    pub _db: Db,
    pub conn: Conn,
}

pub async fn setup() -> TestDb {
    let db = Db::connect_memory().await.expect("connect memory");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    TestDb { _db: db, conn }
}
