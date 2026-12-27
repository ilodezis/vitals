//! Schema creation and migrations compatible with the existing Alembic head
//! (`0041`).
//!
//! * A fresh database gets the full baseline schema, seed rows and the
//!   `alembic_version = 0041` stamp in one atomic transaction.
//! * An existing Alembic-managed database at `0041` is accepted as the
//!   baseline.
//! * Versioned Rust migrations (`RUST_MIGRATIONS`) are then applied on top of
//!   the baseline, tracked in the `rust_migrations` table. Each migration runs
//!   in its own transaction and is recorded only after its SQL succeeds.

use crate::config::seeded_modules;
use crate::db::{dollar_quote_tag, Conn, Db, DbRowHelpers, SqlVal};
use crate::errors::{CoreError, CoreResult};
use crate::timeutils::db_now;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub const ALEMBIC_HEAD: &str = "0041";
const MIGRATIONS_TABLE: &str = "rust_migrations";
const MIGRATION_ADVISORY_LOCK_ID: i64 = 0x5649_5441_4C53_0001; // "VITALS\x00\x01"
const SQLITE_SCHEMA: &str = include_str!("../migrations/schema_sqlite.sql");
const POSTGRES_SCHEMA: &str = include_str!("../migrations/schema_postgres.sql");
const SKINCARE_SEED: &str = include_str!("assets/skincare_products_seed.json");

/// One versioned migration applied after the `0041` baseline.
///
/// `version` identifies the migration in `rust_migrations`; `sqlite` and
/// `postgres` hold the dialect-specific DDL/DML (embedded SQL files or string
/// literals). Statements are split with [`split_sql`].
#[derive(Debug, Clone, Copy)]
pub struct RustMigration {
    pub version: &'static str,
    pub sqlite: &'static str,
    pub postgres: &'static str,
}

/// The steps of a plan with their dates. Kept as a constant because the full
/// backup reads its table list from the DDL (see `data_portability_service`).
pub const PLAN_STEPS_SQLITE: &str = "CREATE TABLE plan_steps (
    id INTEGER NOT NULL,
    title VARCHAR(200) NOT NULL,
    note TEXT,
    remind_at VARCHAR(5),
    status VARCHAR(16) DEFAULT 'open' NOT NULL,
    after_step_id INTEGER,
    closed_at DATETIME,
    date DATE NOT NULL,
    domain VARCHAR(32) DEFAULT 'timeline' NOT NULL,
    source VARCHAR(32) DEFAULT 'manual' NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
    PRIMARY KEY (id)
);
CREATE INDEX ix_plan_steps_domain_date ON plan_steps (domain, date);
CREATE INDEX ix_plan_steps_status_date ON plan_steps (status, date);";

const PLAN_STEPS_POSTGRES: &str = "CREATE TABLE plan_steps (
    id SERIAL NOT NULL,
    title VARCHAR(200) NOT NULL,
    note TEXT,
    remind_at VARCHAR(5),
    status VARCHAR(16) DEFAULT 'open' NOT NULL,
    after_step_id INTEGER,
    closed_at TIMESTAMP WITHOUT TIME ZONE,
    date DATE NOT NULL,
    domain VARCHAR(32) DEFAULT 'timeline' NOT NULL,
    source VARCHAR(32) DEFAULT 'manual' NOT NULL,
    created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL,
    updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL,
    PRIMARY KEY (id)
);
CREATE INDEX ix_plan_steps_domain_date ON plan_steps (domain, date);
CREATE INDEX ix_plan_steps_status_date ON plan_steps (status, date);";

/// Clinical medical records and their attached source files. Kept as a
/// constant because full backups parse the table list from DDL.
pub const MEDICAL_RECORDS_SQLITE: &str = "CREATE TABLE medical_records (
    id INTEGER NOT NULL,
    date DATE NOT NULL,
    kind VARCHAR(24) NOT NULL,
    title VARCHAR(200) NOT NULL,
    specialty VARCHAR(64),
    doctor VARCHAR(128),
    clinic VARCHAR(128),
    summary TEXT,
    findings TEXT,
    recommendations TEXT,
    body TEXT,
    follow_up_date DATE,
    raw_payload_id INTEGER,
    domain VARCHAR(32) DEFAULT 'medical' NOT NULL,
    source VARCHAR(32) DEFAULT 'manual' NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);
CREATE INDEX ix_medical_records_domain_date ON medical_records (domain, date);
CREATE INDEX ix_medical_records_kind_date ON medical_records (kind, date);
CREATE INDEX ix_medical_records_raw_payload_id ON medical_records (raw_payload_id);
CREATE TABLE medical_record_files (
    id INTEGER NOT NULL,
    record_id INTEGER NOT NULL,
    file_key VARCHAR(512) NOT NULL,
    original_name VARCHAR(255),
    mime_type VARCHAR(96) NOT NULL,
    size_bytes BIGINT NOT NULL,
    page_count INTEGER DEFAULT 1 NOT NULL,
    sort_order INTEGER DEFAULT 0 NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(record_id) REFERENCES medical_records (id) ON DELETE CASCADE
);
CREATE INDEX ix_medical_record_files_record_order ON medical_record_files (record_id, sort_order);";

const MEDICAL_RECORDS_POSTGRES: &str = "CREATE TABLE medical_records (
    id SERIAL NOT NULL,
    date DATE NOT NULL,
    kind VARCHAR(24) NOT NULL,
    title VARCHAR(200) NOT NULL,
    specialty VARCHAR(64),
    doctor VARCHAR(128),
    clinic VARCHAR(128),
    summary TEXT,
    findings TEXT,
    recommendations TEXT,
    body TEXT,
    follow_up_date DATE,
    raw_payload_id INTEGER,
    domain VARCHAR(32) DEFAULT 'medical' NOT NULL,
    source VARCHAR(32) DEFAULT 'manual' NOT NULL,
    created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL,
    updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);
CREATE INDEX ix_medical_records_domain_date ON medical_records (domain, date);
CREATE INDEX ix_medical_records_kind_date ON medical_records (kind, date);
CREATE INDEX ix_medical_records_raw_payload_id ON medical_records (raw_payload_id);
CREATE TABLE medical_record_files (
    id SERIAL NOT NULL,
    record_id INTEGER NOT NULL,
    file_key VARCHAR(512) NOT NULL,
    original_name VARCHAR(255),
    mime_type VARCHAR(96) NOT NULL,
    size_bytes BIGINT NOT NULL,
    page_count INTEGER DEFAULT 1 NOT NULL,
    sort_order INTEGER DEFAULT 0 NOT NULL,
    created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(record_id) REFERENCES medical_records (id) ON DELETE CASCADE
);
CREATE INDEX ix_medical_record_files_record_order ON medical_record_files (record_id, sort_order);";

/// Migrations that run on top of the Alembic `0041` baseline. Add new entries
/// in version order; never edit or remove an already released entry.
pub const RUST_MIGRATIONS: &[RustMigration] = &[RustMigration {
    version: "0042_raw_payloads_unique_external_id",
    sqlite: "CREATE UNIQUE INDEX IF NOT EXISTS uq_raw_payloads_domain_source_external \
             ON raw_payloads (domain, source, external_id) WHERE external_id IS NOT NULL;",
    postgres: "CREATE UNIQUE INDEX IF NOT EXISTS uq_raw_payloads_domain_source_external \
               ON raw_payloads (domain, source, external_id) WHERE external_id IS NOT NULL;",
}, RustMigration{
    version:"0043_environment_archive",
    sqlite:"CREATE TABLE environment_archive(station_id TEXT NOT NULL,date TEXT NOT NULL,first_ts DATETIME NOT NULL,last_ts DATETIME NOT NULL,sample_count INTEGER NOT NULL,updated_at DATETIME NOT NULL,payload BLOB NOT NULL,PRIMARY KEY(station_id,date)) WITHOUT ROWID;
        DROP INDEX IF EXISTS ix_environment_samples_domain;
        DROP INDEX IF EXISTS ix_environment_samples_domain_date;
        DROP INDEX IF EXISTS ix_garmin_intraday_domain;
        DROP INDEX IF EXISTS ix_garmin_intraday_domain_date;",
    postgres:"SELECT 1;",
}, RustMigration {
    version: "0044_plan_steps",
    sqlite: PLAN_STEPS_SQLITE,
    postgres: PLAN_STEPS_POSTGRES,
}, RustMigration {
    version: "0045_medical_records",
    sqlite: MEDICAL_RECORDS_SQLITE,
    postgres: MEDICAL_RECORDS_POSTGRES,
}];

#[cfg(test)]
static FAIL_SEED_MIDWAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn split_sql(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &sql[i..];
        if let Some(tag) = dollar_quote_tag(rest) {
            cur.push_str(tag);
            i += tag.len();
            if let Some(end_rel) = sql[i..].find(tag) {
                let end = i + end_rel + tag.len();
                cur.push_str(&sql[i..end]);
                i = end;
            } else {
                cur.push_str(&sql[i..]);
                break;
            }
            continue;
        }
        let ch = rest.chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();
        if ch == '-' && sql[i + ch_len..].starts_with('-') {
            if let Some(nl) = sql[i..].find('\n') {
                let end = i + nl + 1;
                cur.push_str(&sql[i..end]);
                i = end;
            } else {
                cur.push_str(&sql[i..]);
                break;
            }
        } else if ch == '/' && sql[i + ch_len..].starts_with('*') {
            cur.push_str("/*");
            i += 2;
            if let Some(close) = sql[i..].find("*/") {
                let end = i + close + 2;
                cur.push_str(&sql[i..end]);
                i = end;
            } else {
                cur.push_str(&sql[i..]);
                break;
            }
        } else if ch == '\'' {
            cur.push(ch);
            i += ch_len;
            while i < bytes.len() {
                let c = sql[i..].chars().next().unwrap_or('\0');
                let cl = c.len_utf8();
                cur.push(c);
                i += cl;
                if c == '\'' {
                    if sql[i..].starts_with('\'') {
                        cur.push('\'');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        } else if ch == '"' {
            cur.push(ch);
            i += ch_len;
            while i < bytes.len() {
                let c = sql[i..].chars().next().unwrap_or('\0');
                let cl = c.len_utf8();
                cur.push(c);
                i += cl;
                if c == '"' {
                    if sql[i..].starts_with('"') {
                        cur.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        } else if ch == ';' {
            let s = cur.trim();
            if !s.is_empty() {
                out.push(s.to_string());
            }
            cur.clear();
            i += ch_len;
        } else {
            cur.push(ch);
            i += ch_len;
        }
    }
    let s = cur.trim();
    if !s.is_empty() {
        out.push(s.to_string());
    }
    out
}

fn is_missing_table_error(err: &CoreError) -> bool {
    match err {
        CoreError::Db(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("42p01")
                || lower.contains("no such table")
                || (lower.contains("relation") && lower.contains("does not exist"))
        }
        _ => false,
    }
}

pub async fn migrate(db: &Db) -> CoreResult<()> {
    let mut conn = db.acquire().await?;
    migrate_conn(&mut conn).await
}

/// Testable entry point: same as [`migrate`] but with an explicit migration
/// list instead of [`RUST_MIGRATIONS`].
pub async fn migrate_with(db: &Db, migrations: &[RustMigration]) -> CoreResult<()> {
    let mut conn = db.acquire().await?;
    migrate_conn_with(&mut conn, migrations).await
}

pub async fn migrate_conn(conn: &mut Conn) -> CoreResult<()> {
    migrate_conn_with(conn, RUST_MIGRATIONS).await
}

pub async fn migrate_conn_with(conn: &mut Conn, migrations: &[RustMigration]) -> CoreResult<()> {
    let locked = if conn.is_postgres() {
        conn.query_one(
            "SELECT pg_advisory_lock(?) AS locked",
            vec![MIGRATION_ADVISORY_LOCK_ID.into()],
        )
        .await?;
        true
    } else {
        false
    };
    let res = migrate_conn_with_unlocked(conn, migrations).await;
    if locked {
        let _ = conn
            .query_one(
                "SELECT pg_advisory_unlock(?) AS unlocked",
                vec![MIGRATION_ADVISORY_LOCK_ID.into()],
            )
            .await;
    }
    res
}

async fn migrate_conn_with_unlocked(
    conn: &mut Conn,
    migrations: &[RustMigration],
) -> CoreResult<()> {
    let existing = conn
        .query_one("SELECT version_num FROM alembic_version LIMIT 1", vec![])
        .await;
    match existing {
        Ok(Some(row)) => {
            let v = row.str("version_num").unwrap_or_default();
            if v != ALEMBIC_HEAD {
                return Err(CoreError::Validation(format!(
                    "database is at alembic revision {v}, expected {ALEMBIC_HEAD}; this build supports the {ALEMBIC_HEAD} baseline before applying versioned Rust migrations"
                )));
            }
            return apply_rust_migrations(conn, migrations).await;
        }
        Ok(None) => {
            return Err(CoreError::Validation(
                "alembic_version table is empty; refusing to guess schema state".to_string(),
            ));
        }
        Err(err) if is_missing_table_error(&err) => {}
        Err(err) => return Err(err),
    }

    // Fresh database: ensure it is truly empty before creating the schema.
    let probe = if conn.is_postgres() {
        conn.query_one(
            "SELECT table_name AS name FROM information_schema.tables WHERE table_schema = 'public' AND table_name = 'weight_logs'",
            vec![],
        )
        .await?
    } else {
        conn.query_one(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'weight_logs'",
            vec![],
        )
        .await?
    };
    if probe.is_some() {
        return Err(CoreError::Validation(
            "database has tables but no alembic_version; refusing to overwrite".to_string(),
        ));
    }

    // Baseline creation is one transaction: any DDL/seed/stamp failure leaves
    // no partial schema behind.
    conn.begin().await?;
    if let Err(err) = create_fresh_schema(conn).await {
        let _ = conn.rollback().await;
        return Err(err);
    }
    conn.commit().await?;

    apply_rust_migrations(conn, migrations).await
}

async fn create_fresh_schema(conn: &mut Conn) -> CoreResult<()> {
    let schema = if conn.is_postgres() {
        POSTGRES_SCHEMA
    } else {
        SQLITE_SCHEMA
    };
    for stmt in split_sql(schema) {
        conn.execute_simple(&stmt).await?;
    }
    conn.execute_simple(
        "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY)",
    )
    .await?;
    conn.execute(
        "INSERT INTO alembic_version (version_num) VALUES (?)",
        vec![ALEMBIC_HEAD.into()],
    )
    .await?;
    seed_fresh(conn).await?;
    Ok(())
}

pub async fn apply_rust_migrations(
    conn: &mut Conn,
    migrations: &[RustMigration],
) -> CoreResult<()> {
    ensure_migrations_table(conn).await?;
    let rows = conn
        .query_all(
            &format!("SELECT version FROM {MIGRATIONS_TABLE} ORDER BY version"),
            vec![],
        )
        .await?;
    let mut applied: HashSet<String> = rows.iter().filter_map(|row| row.str("version")).collect();

    let mut seen: HashSet<&str> = HashSet::new();
    for migration in migrations {
        if !seen.insert(migration.version) {
            return Err(CoreError::Validation(format!(
                "duplicate Rust migration version '{}'",
                migration.version
            )));
        }
        if applied.contains(migration.version) {
            continue;
        }
        conn.begin().await?;
        let outcome: CoreResult<()> = async {
            let sql = if conn.is_postgres() {
                migration.postgres
            } else {
                migration.sqlite
            };
            for stmt in split_sql(sql) {
                conn.execute_simple(&stmt).await?;
            }
            conn.execute(
                "INSERT INTO rust_migrations (version, applied_at) VALUES (?, ?)",
                vec![migration.version.into(), SqlVal::DateTime(db_now())],
            )
            .await?;
            Ok(())
        }
        .await;
        match outcome {
            Ok(()) => {
                if let Err(err) = conn.commit().await {
                    let _ = conn.rollback().await;
                    return Err(CoreError::Db(format!(
                        "rust migration '{}' commit failed: {err}",
                        migration.version
                    )));
                }
                applied.insert(migration.version.to_string());
            }
            Err(err) => {
                let _ = conn.rollback().await;
                return Err(CoreError::Db(format!(
                    "rust migration '{}' failed: {err}",
                    migration.version
                )));
            }
        }
    }
    Ok(())
}

async fn ensure_migrations_table(conn: &mut Conn) -> CoreResult<()> {
    let exists = if conn.is_postgres() {
        conn.query_one(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_name = ?",
            vec![MIGRATIONS_TABLE.into()],
        )
        .await?
    } else {
        conn.query_one(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            vec![MIGRATIONS_TABLE.into()],
        )
        .await?
    };
    if exists.is_none() {
        conn.execute_simple(&format!(
            "CREATE TABLE IF NOT EXISTS {MIGRATIONS_TABLE} (\
             version VARCHAR(128) NOT NULL PRIMARY KEY, \
             applied_at TIMESTAMP NOT NULL)"
        ))
        .await?;
        conn.commit().await?;
    }
    Ok(())
}

async fn seed_fresh(conn: &mut Conn) -> CoreResult<()> {
    let now = db_now();
    let modules = modules_seed_json();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
        vec![
            "enabled_modules".into(),
            SqlVal::json_opt(Some(modules)),
            now.into(),
            now.into(),
        ],
    )
    .await?;

    #[cfg(test)]
    if FAIL_SEED_MIDWAY.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(CoreError::Internal("simulated seed failure".to_string()));
    }

    let products: Vec<Value> = serde_json::from_str(SKINCARE_SEED)
        .map_err(|e| CoreError::Internal(format!("invalid embedded skincare seed JSON: {e}")))?;
    for p in products {
        let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let ptype = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let active = p.get("active_ingredient").and_then(|v| v.as_str());
        let desc = p.get("description").and_then(|v| v.as_str());
        let usage = p.get("usage_instructions").and_then(|v| v.as_str());
        let default_time = p
            .get("default_time")
            .and_then(|v| v.as_str())
            .unwrap_or("evening");
        let days = p.get("schedule_days").cloned().unwrap_or(json!([]));
        let is_active = p.get("active").and_then(|v| v.as_bool()).unwrap_or(true);
        let active_flag = guess_skincare_flag(&[Some(ptype), Some(name), active]);
        conn.execute(
            "INSERT INTO skincare_products (created_at, updated_at, name, type, active_ingredient, description, usage_instructions, default_time, schedule_days, active, active_flag) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                now.into(),
                now.into(),
                name.into(),
                ptype.into(),
                SqlVal::text_opt(active.map(|s| s.to_string())),
                SqlVal::text_opt(desc.map(|s| s.to_string())),
                SqlVal::text_opt(usage.map(|s| s.to_string())),
                default_time.into(),
                SqlVal::Json(days),
                is_active.into(),
                SqlVal::text_opt(active_flag.map(|s| s.to_string())),
            ],
        )
        .await?;
    }
    Ok(())
}

/// Keyword guess for a skincare product's `active_flag`, mirroring Alembic
/// migration 0038 (`guess_flag`) and `vitals-care`'s `skincare_service`.
pub fn guess_skincare_flag(texts: &[Option<&str>]) -> Option<&'static str> {
    const FLAG_KEYWORDS: &[(&str, &[&str])] = &[
        (
            "retinoid",
            &[
                "ретино",
                "адапален",
                "третиноин",
                "дифферин",
                "retino",
                "adapalene",
                "tretinoin",
            ],
        ),
        ("azelaic", &["азела", "azela"]),
        ("benzoyl_peroxide", &["бензоил", "benzoyl"]),
        ("peel", &["пилинг", "aha", "bha", "peel"]),
        (
            "vitamin_c",
            &["витамин c", "витамин с", "аскорб", "vitamin c", "ascorb"],
        ),
        ("niacinamide_spf", &["ниацинамид", "spf", "niacinamide"]),
        ("moisturizer", &["увлажн", "крем", "moistur", "cream"]),
    ];
    let haystack = texts
        .iter()
        .filter_map(|t| *t)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    for (flag, words) in FLAG_KEYWORDS {
        if words.iter().any(|w| haystack.contains(w)) {
            return Some(flag);
        }
    }
    None
}

pub fn modules_seed_json() -> Value {
    let mut m = Map::new();
    for (k, v) in seeded_modules() {
        m.insert(k.to_string(), Value::Bool(v));
    }
    Value::Object(m)
}

/// Creates the schema, ignoring an existing compatible one (used by tests/local).
pub async fn ensure_schema(db: &Db) -> CoreResult<()> {
    let mut conn = db.acquire().await?;
    migrate_conn(&mut conn).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DbRowHelpers;

    #[tokio::test]
    async fn failed_fresh_seed_rolls_back_ddl_seed_and_alembic_version() {
        let db = Db::connect_memory().await.expect("connect");
        FAIL_SEED_MIDWAY.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut conn = db.acquire().await.expect("acquire");
        let err = migrate_conn(&mut conn).await;
        FAIL_SEED_MIDWAY.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(err.is_err(), "seed failpoint must abort migration");

        let tables = conn
            .query_all(
                "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
                vec![],
            )
            .await
            .expect("sqlite_master");
        let names: Vec<String> = tables.iter().filter_map(|r| r.str("name")).collect();
        assert!(
            !names.iter().any(|n| n == "alembic_version"),
            "alembic_version must be rolled back: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "app_settings"),
            "seed table must be rolled back: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "skincare_products"),
            "skincare seed table must be rolled back: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "weight_logs"),
            "schema DDL must be rolled back: {names:?}"
        );
        drop(conn);

        // The failed attempt left nothing behind, so a clean retry succeeds.
        migrate(&db).await.expect("retry after rollback");
    }

    #[test]
    fn skincare_guess_flag_matches_0038_keywords() {
        assert_eq!(
            guess_skincare_flag(&[Some("Ретиноид"), Some("Дифферин")]),
            Some("retinoid")
        );
        assert_eq!(
            guess_skincare_flag(&[Some("Азелаин"), None]),
            Some("azelaic")
        );
        assert_eq!(
            guess_skincare_flag(&[Some("Кислотный пилинг"), None]),
            Some("peel")
        );
        assert_eq!(
            guess_skincare_flag(&[Some("Ниацинамид + SPF"), None]),
            Some("niacinamide_spf")
        );
        assert_eq!(
            guess_skincare_flag(&[Some("Увлажнение"), None]),
            Some("moisturizer")
        );
        assert_eq!(guess_skincare_flag(&[Some("прочее")]), None);
    }
}
