//! Offline tool. Read one PostgreSQL snapshot and publish only a verified file.
use futures::TryStreamExt;
use jiff::tz::TimeZone;
use rusqlite::{params_from_iter, types::Value, Connection};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, Row, ValueRef};
use std::{collections::BTreeSet, fs, path::Path};
use vitals_core::db::{format_sqlite_datetime, PgTimestamp, PgTimestamptz};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn validate(db: &Connection) -> Result<()> {
    let result: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if result != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("foreign key violation".into());
    }
    let head: String = db.query_row("SELECT version_num FROM alembic_version", [], |r| r.get(0))?;
    if head != vitals_core::migrate::ALEMBIC_HEAD {
        return Err("unexpected baseline".into());
    }
    Ok(())
}

pub fn backup(src: &Path, dst: &Path) -> Result<()> {
    let source = Connection::open_with_flags(src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    fs::File::create_new(dst)?;
    let mut target = Connection::open(dst)?;
    rusqlite::backup::Backup::new(&source, &mut target)?.run_to_completion(
        1024,
        std::time::Duration::from_millis(5),
        None,
    )?;
    validate(&target)?;
    Ok(())
}

fn digest(h: &mut Sha256, cell: &Value) {
    match cell {
        Value::Null => h.update([0]),
        Value::Integer(n) => {
            h.update([1]);
            h.update(n.to_le_bytes())
        }
        Value::Real(n) => {
            h.update([2]);
            h.update(n.to_le_bytes())
        }
        Value::Text(t) => {
            h.update([3]);
            h.update((t.len() as u64).to_le_bytes());
            h.update(t.as_bytes())
        }
        Value::Blob(b) => {
            h.update([4]);
            h.update((b.len() as u64).to_le_bytes());
            h.update(b)
        }
    }
}

fn sqlite_cell(row: &sqlx::postgres::PgRow, i: usize, ty: &str) -> Result<Value> {
    if row.try_get_raw(i)?.is_null() {
        return Ok(Value::Null);
    }
    Ok(match ty {
        "int2" => Value::Integer(row.try_get::<i16, _>(i)?.into()),
        "int4" => Value::Integer(row.try_get::<i32, _>(i)?.into()),
        "int8" => Value::Integer(row.try_get(i)?),
        "bool" => Value::Integer(row.try_get::<bool, _>(i)?.into()),
        "float8" => Value::Real(row.try_get(i)?),
        "bytea" => Value::Blob(row.try_get(i)?),
        "timestamp" => Value::Text(format_sqlite_datetime(row.try_get::<PgTimestamp, _>(i)?.0)),
        "timestamptz" => Value::Text(format_sqlite_datetime(
            TimeZone::UTC.to_datetime(row.try_get::<PgTimestamptz, _>(i)?.0),
        )),
        "date" | "time" | "jsonb" | "text" | "varchar" => Value::Text(row.try_get(i)?),
        _ => return Err(format!("unsupported column type {ty}").into()),
    })
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

async fn copy(pg: &mut PgConnection, db: &Connection, table: &str) -> Result<u64> {
    let fields:Vec<(String,String)>=sqlx::query_as("SELECT column_name::text,udt_name::text FROM information_schema.columns WHERE table_schema='public' AND table_name=$1 ORDER BY ordinal_position")
        .bind(table).fetch_all(&mut *pg).await?;
    let names: Vec<_> = fields.iter().map(|(name, _)| quote(name)).collect();
    let mut schema = db.prepare("SELECT name,pk FROM pragma_table_info(?)")?;
    let cols = schema
        .query_map([table], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if cols.len() != names.len() || cols.iter().any(|(name, _)| !names.contains(&quote(name))) {
        return Err(format!("column mismatch: {table}").into());
    }
    let key = quote(
        &cols
            .iter()
            .find(|(_, pk)| *pk == 1)
            .ok_or("missing primary key")?
            .0,
    );
    let src = fields
        .iter()
        .map(|(name, ty)| match ty.as_str() {
            "date" | "time" | "jsonb" => format!("{}::text", quote(name)),
            _ => quote(name),
        })
        .collect::<Vec<_>>()
        .join(",");
    let name = quote(table);
    let columns = names.join(",");
    let marks = vec!["?"; names.len()].join(",");
    let mut insert = db.prepare(&format!("INSERT INTO {name} ({columns}) VALUES ({marks})"))?;
    let query = format!("SELECT {src} FROM public.{name} ORDER BY {key}");
    let mut stream = sqlx::query(AssertSqlSafe(query)).fetch(&mut *pg);
    let mut expected = Sha256::new();
    let mut actual = Sha256::new();
    let mut n = 0;
    while let Some(row) = stream.try_next().await? {
        let mut cells = Vec::with_capacity(fields.len());
        for (i, (_, ty)) in fields.iter().enumerate() {
            let cell = sqlite_cell(&row, i, ty)?;
            digest(&mut expected, &cell);
            cells.push(cell);
        }
        insert.execute(params_from_iter(cells))?;
        n += 1;
    }
    let mut stmt = db.prepare(&format!("SELECT {columns} FROM {name} ORDER BY {key}"))?;
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        for i in 0..fields.len() {
            digest(&mut actual, &row.get::<_, Value>(i)?)
        }
        count += 1;
    }
    if count != n || actual.finalize() != expected.finalize() {
        return Err(format!("verification failed: {table}").into());
    }
    println!("verified {table}: {n}");
    Ok(n)
}

pub async fn import(url: &str, path: &Path) -> Result<()> {
    if path.exists() {
        return Err("destination exists".into());
    }
    let url = url.replacen("postgresql+asyncpg:", "postgresql:", 1);
    let mut pg = PgConnection::connect(&url).await?;
    sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut pg)
        .await?;
    sqlx::query("SET LOCAL DateStyle='ISO, YMD'")
        .execute(&mut pg)
        .await?;
    let tables = sqlx::query_scalar::<_, String>(
        "SELECT tablename::text FROM pg_tables WHERE schemaname='public' ORDER BY tablename",
    )
    .fetch_all(&mut pg)
    .await?;
    let temp = path.with_added_extension("partial");
    fs::File::create_new(&temp)?;
    let mut db = Connection::open(&temp)?;
    db.execute_batch(
        "PRAGMA foreign_keys=OFF; PRAGMA cache_size=-32768; PRAGMA auto_vacuum=INCREMENTAL;",
    )?;
    let tx = db.transaction()?;
    let schema = include_str!("../../vitals-core/migrations/schema_sqlite.sql");
    let (indexes, definitions): (Vec<_>, Vec<_>) = vitals_core::migrate::split_sql(schema)
        .into_iter()
        .partition(|s| s.starts_with("CREATE INDEX") || s.starts_with("CREATE UNIQUE INDEX"));
    for stmt in definitions {
        tx.execute_batch(&stmt)?
    }
    tx.execute_batch("CREATE TABLE alembic_version(version_num TEXT PRIMARY KEY NOT NULL);
        CREATE TABLE rust_migrations(version TEXT PRIMARY KEY NOT NULL,applied_at TIMESTAMP NOT NULL);")?;
    let local = tx
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    if tables.iter().cloned().collect::<BTreeSet<_>>() != local {
        return Err("table inventory mismatch".into());
    }
    let mut n = 0;
    for table in &tables {
        n += copy(&mut pg, &tx, table).await?
    }
    sqlx::query("ROLLBACK").execute(&mut pg).await?;
    for stmt in indexes {
        tx.execute_batch(&stmt)?
    }
    let versions = tx
        .prepare("SELECT version FROM rust_migrations")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if versions != ["0042_raw_payloads_unique_external_id"] {
        return Err("expected PostgreSQL revision 0042".into());
    }
    tx.execute_batch(vitals_core::migrate::RUST_MIGRATIONS[0].sqlite)?;
    tx.commit()?;
    validate(&db)?;
    drop(db);
    fs::hard_link(&temp, path)?;
    fs::remove_file(temp)?;
    println!("verified {} tables, {n} rows", tables.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_preserves_blobs_and_rejects_overwrite() {
        let dir = std::env::temp_dir().join(format!("vitals-backup-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("input.db");
        let out = dir.join("snapshot.db");
        let db = Connection::open(&src).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE alembic_version(version_num TEXT);
            INSERT INTO alembic_version VALUES('0041'); CREATE TABLE keys(k BLOB); INSERT INTO keys VALUES(x'00ff')").unwrap();
        backup(&src, &out).unwrap();
        assert!(backup(&src, &out).is_err());
        let copy = Connection::open(&out).unwrap();
        assert_eq!(
            copy.query_row("SELECT k FROM keys", [], |r| r.get::<_, Vec<u8>>(0))
                .unwrap(),
            [0, 255]
        );
        drop((db, copy));
        fs::remove_file(src).unwrap();
        fs::remove_file(out).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
