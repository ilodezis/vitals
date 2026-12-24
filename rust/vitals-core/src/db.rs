//! Database layer: a thin dynamic wrapper over sqlx that works with both
//! PostgreSQL (production) and SQLite (tests/local dev), exposing rows as JSON
//! maps to keep the service code direct and portable.

use crate::config::DbSettings;
use crate::errors::{CoreError, CoreResult};
use base64::Engine;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde_json::{Map, Value};
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{
    PgArgumentBuffer, PgConnectOptions, PgHasArrayType, PgPool, PgPoolOptions, PgRow, PgTypeInfo,
    PgValueFormat, PgValueRef,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions, SqliteRow};
use sqlx::{Column, Decode, Encode, Executor, Postgres, Row, Sqlite, Type, TypeInfo, ValueRef};
use std::mem;
use std::str::FromStr;
use std::time::Duration;

const PG_EPOCH_DATE: Date = Date::constant(2000, 1, 1);
const PG_EPOCH_DATETIME: DateTime = DateTime::constant(2000, 1, 1, 0, 0, 0, 0);
/// 2000-01-01T00:00:00Z in UNIX seconds (10,957 days * 86,400 s).
const PG_EPOCH_TIMESTAMP: Timestamp = Timestamp::constant(946_684_800, 0);
const MICROS_PER_DAY: i64 = 86_400 * 1_000_000;

const PG_OID_DATE: Oid = Oid(1082);
const PG_OID_DATE_ARRAY: Oid = Oid(1182);
const PG_OID_TIME: Oid = Oid(1083);
const PG_OID_TIME_ARRAY: Oid = Oid(1183);
const PG_OID_TIMESTAMP: Oid = Oid(1114);
const PG_OID_TIMESTAMP_ARRAY: Oid = Oid(1115);
const PG_OID_TIMESTAMPTZ: Oid = Oid(1184);
const PG_OID_TIMESTAMPTZ_ARRAY: Oid = Oid(1185);

/// PostgreSQL `DATE` codec wrapper for [`jiff::civil::Date`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgDate(pub Date);

impl PgDate {
    fn decode_binary(days: i32) -> Result<Self, BoxDynError> {
        PG_EPOCH_DATE
            .checked_add(days.days())
            .map(Self)
            .map_err(|e| {
                format!("Postgres DATE out of range ({days} days from 2000-01-01): {e}").into()
            })
    }

    fn decode_text(s: &str) -> Result<Self, BoxDynError> {
        s.trim()
            .parse::<Date>()
            .map(Self)
            .map_err(|e| format!("invalid Postgres DATE text {s:?}: {e}").into())
    }
}

impl Type<Postgres> for PgDate {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_DATE)
    }
}

impl PgHasArrayType for PgDate {
    fn array_type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_DATE_ARRAY)
    }
}

impl Encode<'_, Postgres> for PgDate {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let days: i32 = (self.0 - PG_EPOCH_DATE).get_days();
        Encode::<Postgres>::encode(days, buf)
    }

    fn size_hint(&self) -> usize {
        mem::size_of::<i32>()
    }
}

impl<'r> Decode<'r, Postgres> for PgDate {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        match value.format() {
            PgValueFormat::Binary => {
                let days: i32 = Decode::<Postgres>::decode(value)?;
                Self::decode_binary(days)
            }
            PgValueFormat::Text => Self::decode_text(value.as_str()?),
        }
    }
}

/// PostgreSQL `TIMESTAMP` (without time zone) codec wrapper for [`jiff::civil::DateTime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgTimestamp(pub DateTime);

impl PgTimestamp {
    fn decode_binary(us: i64) -> Result<Self, BoxDynError> {
        PG_EPOCH_DATETIME
            .checked_add(SignedDuration::from_micros(us))
            .map(Self)
            .map_err(|e| {
                format!("Postgres TIMESTAMP out of range ({us} us from 2000-01-01): {e}").into()
            })
    }

    fn decode_text(s: &str) -> Result<Self, BoxDynError> {
        crate::timeutils::parse_datetime(s)
            .map(Self)
            .ok_or_else(|| format!("invalid Postgres TIMESTAMP text {s:?}").into())
    }
}

impl Type<Postgres> for PgTimestamp {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_TIMESTAMP)
    }
}

impl PgHasArrayType for PgTimestamp {
    fn array_type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_TIMESTAMP_ARRAY)
    }
}

impl Encode<'_, Postgres> for PgTimestamp {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let dur = PG_EPOCH_DATETIME.duration_until(self.0);
        let micros = i64::try_from(dur.as_micros())
            .map_err(|_| format!("DateTime out of range for Postgres TIMESTAMP: {}", self.0))?;
        Encode::<Postgres>::encode(micros, buf)
    }

    fn size_hint(&self) -> usize {
        mem::size_of::<i64>()
    }
}

impl<'r> Decode<'r, Postgres> for PgTimestamp {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        match value.format() {
            PgValueFormat::Binary => {
                let us: i64 = Decode::<Postgres>::decode(value)?;
                Self::decode_binary(us)
            }
            PgValueFormat::Text => Self::decode_text(value.as_str()?),
        }
    }
}

/// PostgreSQL `TIMESTAMPTZ` codec wrapper for [`jiff::Timestamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgTimestamptz(pub Timestamp);

impl PgTimestamptz {
    fn decode_binary(us: i64) -> Result<Self, BoxDynError> {
        PG_EPOCH_TIMESTAMP
            .checked_add(SignedDuration::from_micros(us))
            .map(Self)
            .map_err(|e| {
                format!(
                    "Postgres TIMESTAMPTZ out of range ({us} us from 2000-01-01T00:00:00Z): {e}"
                )
                .into()
            })
    }

    fn decode_text(s: &str) -> Result<Self, BoxDynError> {
        s.trim()
            .parse::<Timestamp>()
            .map(Self)
            .map_err(|e| format!("invalid Postgres TIMESTAMPTZ text {s:?}: {e}").into())
    }
}

impl Type<Postgres> for PgTimestamptz {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_TIMESTAMPTZ)
    }
}

impl PgHasArrayType for PgTimestamptz {
    fn array_type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_TIMESTAMPTZ_ARRAY)
    }
}

impl Encode<'_, Postgres> for PgTimestamptz {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let dur = PG_EPOCH_TIMESTAMP.duration_until(self.0);
        let micros = i64::try_from(dur.as_micros()).map_err(|_| {
            format!(
                "Timestamp out of range for Postgres TIMESTAMPTZ: {}",
                self.0
            )
        })?;
        Encode::<Postgres>::encode(micros, buf)
    }

    fn size_hint(&self) -> usize {
        mem::size_of::<i64>()
    }
}

impl<'r> Decode<'r, Postgres> for PgTimestamptz {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        match value.format() {
            PgValueFormat::Binary => {
                let us: i64 = Decode::<Postgres>::decode(value)?;
                Self::decode_binary(us)
            }
            PgValueFormat::Text => Self::decode_text(value.as_str()?),
        }
    }
}

/// PostgreSQL `TIME` codec wrapper for [`jiff::civil::Time`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgTime(pub Time);

impl PgTime {
    fn decode_binary(us: i64) -> Result<Self, BoxDynError> {
        if !(0..MICROS_PER_DAY).contains(&us) {
            return Err(
                format!("Postgres TIME out of range ({us} microseconds from midnight)").into(),
            );
        }
        let total_secs = us / 1_000_000;
        let micros = (us % 1_000_000) as i32;
        let hour = (total_secs / 3600) as i8;
        let minute = ((total_secs % 3600) / 60) as i8;
        let second = (total_secs % 60) as i8;
        Time::new(hour, minute, second, micros * 1000)
            .map(Self)
            .map_err(|e| format!("invalid Postgres TIME ({us} us): {e}").into())
    }

    fn decode_text(s: &str) -> Result<Self, BoxDynError> {
        s.trim()
            .parse::<Time>()
            .map(Self)
            .map_err(|e| format!("invalid Postgres TIME text {s:?}: {e}").into())
    }
}

impl Type<Postgres> for PgTime {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_TIME)
    }
}

impl PgHasArrayType for PgTime {
    fn array_type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(PG_OID_TIME_ARRAY)
    }
}

impl Encode<'_, Postgres> for PgTime {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let micros: i64 = i64::from(self.0.hour()) * 3_600_000_000
            + i64::from(self.0.minute()) * 60_000_000
            + i64::from(self.0.second()) * 1_000_000
            + i64::from(self.0.subsec_nanosecond() / 1000);
        Encode::<Postgres>::encode(micros, buf)
    }

    fn size_hint(&self) -> usize {
        mem::size_of::<i64>()
    }
}

impl<'r> Decode<'r, Postgres> for PgTime {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        match value.format() {
            PgValueFormat::Binary => {
                let us: i64 = Decode::<Postgres>::decode(value)?;
                Self::decode_binary(us)
            }
            PgValueFormat::Text => Self::decode_text(value.as_str()?),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Dialect {
    Postgres,
    Sqlite,
}

pub enum DbPool {
    Pg(PgPool),
    Sqlite(SqlitePool, bool),
}

#[derive(Clone)]
pub struct Db {
    pool: std::sync::Arc<DbPool>,
}

impl Db {
    pub fn dialect(&self) -> Dialect {
        match &*self.pool {
            DbPool::Pg(_) => Dialect::Postgres,
            DbPool::Sqlite(_, _) => Dialect::Sqlite,
        }
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self.dialect(), Dialect::Postgres)
    }

    pub async fn connect(url: &str) -> CoreResult<Self> {
        let settings = DbSettings::from_env();
        Self::connect_with_settings(url, &settings).await
    }

    /// Connect with explicit pool/timeout settings. `Db::connect` reads these
    /// from the environment via [`DbSettings::from_env`].
    pub async fn connect_with_settings(url: &str, settings: &DbSettings) -> CoreResult<Self> {
        let normalized = normalize_url(url);
        if normalized.starts_with("sqlite:") || normalized.starts_with("sqlite") {
            let is_memory = normalized.contains(":memory:") || normalized == "sqlite::memory:";
            let max_conns = if is_memory { 1 } else { 4 };
            let options = SqliteConnectOptions::from_str(&normalized)
                .map_err(|e| CoreError::Db(format!("sqlite options: {e}")))?
                .create_if_missing(!normalized.ends_with("mode=rw"))
                .foreign_keys(true)
                .synchronous(sqlx::sqlite::SqliteSynchronous::Full)
                .busy_timeout(Duration::from_millis(settings.statement_timeout_ms));
            let options = if is_memory {
                options
            } else {
                options.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            };
            let pool = SqlitePoolOptions::new()
                .max_connections(max_conns)
                .min_connections(if max_conns == 1 { 1 } else { 0 })
                .idle_timeout(None)
                .max_lifetime(None)
                .acquire_timeout(Duration::from_secs(settings.pool_timeout))
                .connect_with(options)
                .await
                .map_err(|e| CoreError::Db(format!("sqlite connect: {e}")))?;
            Ok(Self {
                pool: std::sync::Arc::new(DbPool::Sqlite(pool, is_memory)),
            })
        } else {
            // Pin every session to UTC so naive UTC binds to TIMESTAMPTZ columns
            // are unambiguous regardless of the server/container timezone. The
            // per-statement timeout is negotiated as a startup parameter too.
            let startup = postgres_startup_options(settings);
            let startup_refs: Vec<(&str, &str)> =
                startup.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let options = PgConnectOptions::from_str(&normalized)
                .map_err(|e| CoreError::Db(format!("postgres options: {e}")))?
                .options(startup_refs);
            let pool = PgPoolOptions::new()
                .max_connections(settings.pg_max_connections())
                .acquire_timeout(Duration::from_secs(settings.pool_timeout))
                .max_lifetime(Some(Duration::from_secs(settings.pool_recycle)))
                .connect_with(options)
                .await
                .map_err(|e| CoreError::Db(format!("postgres connect: {e}")))?;
            Ok(Self {
                pool: std::sync::Arc::new(DbPool::Pg(pool)),
            })
        }
    }

    pub async fn connect_memory() -> CoreResult<Self> {
        Self::connect("sqlite::memory:").await
    }

    pub async fn acquire(&self) -> CoreResult<Conn> {
        match &*self.pool {
            DbPool::Pg(pool) => {
                let c = pool
                    .acquire()
                    .await
                    .map_err(|e| CoreError::Db(format!("acquire pg: {e}")))?;
                Ok(Conn {
                    inner: Some(ConnInner::Pg(c)),
                    in_tx: false,
                    is_memory_sqlite: false,
                })
            }
            DbPool::Sqlite(pool, is_memory) => {
                let c = pool
                    .acquire()
                    .await
                    .map_err(|e| CoreError::Db(format!("acquire sqlite: {e}")))?;
                Ok(Conn {
                    inner: Some(ConnInner::Sqlite(c)),
                    in_tx: false,
                    is_memory_sqlite: *is_memory,
                })
            }
        }
    }

    pub async fn ping(&self) -> CoreResult<()> {
        let mut conn = self.acquire().await?;
        conn.execute_simple("SELECT 1").await?;
        Ok(())
    }

    /// Close every pooled connection (used by tests that own a temp SQLite
    /// file and need its handle released before deleting the file).
    pub async fn close(&self) {
        match &*self.pool {
            DbPool::Pg(pool) => pool.close().await,
            DbPool::Sqlite(pool, _) => pool.close().await,
        }
    }
}

fn normalize_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("sqlite+aiosqlite://") {
        format!("sqlite:{rest}")
    } else if url == "sqlite+aiosqlite:///:memory:" {
        "sqlite::memory:".to_string()
    } else if let Some(rest) = url.strip_prefix("postgresql+asyncpg://") {
        format!("postgresql://{rest}")
    } else if let Some(rest) = url.strip_prefix("postgresql+psycopg://") {
        format!("postgresql://{rest}")
    } else if let Some(rest) = url.strip_prefix("postgres://") {
        format!("postgresql://{rest}")
    } else if url.starts_with("sqlite://") && !url.starts_with("sqlite:///") {
        url.to_string()
    } else if url == "sqlite:///:memory:" {
        "sqlite::memory:".to_string()
    } else {
        url.to_string()
    }
}

pub enum ConnInner {
    Pg(sqlx::pool::PoolConnection<Postgres>),
    Sqlite(sqlx::pool::PoolConnection<Sqlite>),
}

pub struct Conn {
    inner: Option<ConnInner>,
    /// True while an explicit or implicit transaction is open on this
    /// connection. Writes open one lazily (mirroring SQLAlchemy's autobegin),
    /// so `commit()`/`rollback()` always have the expected meaning.
    in_tx: bool,
    /// In-memory SQLite destroys the entire database when its sole connection
    /// is closed, so Drop must roll back instead of calling `close_on_drop()`.
    is_memory_sqlite: bool,
}

impl Conn {
    fn inner_mut(&mut self) -> &mut ConnInner {
        self.inner
            .as_mut()
            .expect("Conn inner accessed while released")
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self.inner, Some(ConnInner::Pg(_)))
    }

    async fn raw_execute_simple(&mut self, sql: &str) -> CoreResult<u64> {
        match self.inner_mut() {
            ConnInner::Pg(c) => {
                let res = c
                    .execute(sqlx::AssertSqlSafe(sql))
                    .await
                    .map_err(|e| CoreError::Db(format!("pg simple execute: {e} ({sql})")))?;
                Ok(res.rows_affected())
            }
            ConnInner::Sqlite(c) => {
                let res = c
                    .execute(sqlx::AssertSqlSafe(sql))
                    .await
                    .map_err(|e| CoreError::Db(format!("sqlite simple execute: {e} ({sql})")))?;
                Ok(res.rows_affected())
            }
        }
    }

    async fn ensure_tx(&mut self) -> CoreResult<()> {
        if !self.in_tx {
            let stmt = if self.is_postgres() || self.is_memory_sqlite {
                "BEGIN"
            } else {
                "BEGIN IMMEDIATE"
            };
            // Close on cancellation even if BEGIN was still queued.
            self.in_tx = true;
            if let Err(e) = self.raw_execute_simple(stmt).await {
                self.in_tx = false;
                return Err(e);
            }
        }
        Ok(())
    }

    /// True while an explicit or lazily-begun transaction is open.
    pub fn is_in_transaction(&self) -> bool {
        self.in_tx
    }

    /// Explicitly begin a transaction. Idempotent: if a write already opened
    /// one lazily (autobegin), or `begin()` was called twice, this is a no-op.
    pub async fn begin(&mut self) -> CoreResult<()> {
        self.ensure_tx().await
    }

    /// Start a transaction for a multi-query read that must see one state of the
    /// database. Unlike [`Conn::begin`] it takes no write lock, so writers keep
    /// going. A no-op inside an open transaction; end it with `rollback`.
    pub async fn begin_snapshot(&mut self) -> CoreResult<()> {
        if !self.in_tx {
            let stmt = if self.is_postgres() {
                "BEGIN ISOLATION LEVEL REPEATABLE READ"
            } else {
                "BEGIN"
            };
            // Close on cancellation even if BEGIN was still queued.
            self.in_tx = true;
            if let Err(e) = self.raw_execute_simple(stmt).await {
                self.in_tx = false;
                return Err(e);
            }
        }
        Ok(())
    }

    pub async fn commit(&mut self) -> CoreResult<()> {
        if !self.in_tx {
            // Autocommit-only or read-only connection: nothing to commit.
            return Ok(());
        }
        let res = self.raw_execute_simple("COMMIT").await;
        if res.is_ok() {
            self.in_tx = false;
        }
        res.map(|_| ())
    }

    pub async fn rollback(&mut self) -> CoreResult<()> {
        if !self.in_tx {
            return Ok(());
        }
        let res = self.raw_execute_simple("ROLLBACK").await;
        if res.is_ok() {
            self.in_tx = false;
        }
        res.map(|_| ())
    }

    pub async fn execute_simple(&mut self, sql: &str) -> CoreResult<u64> {
        let trimmed = sql.trim();
        let keyword = first_sql_keyword(trimmed);
        let upper = strip_leading_sql_comments(trimmed).to_ascii_uppercase();
        match keyword.as_str() {
            "BEGIN" | "START" => {
                self.ensure_tx().await?;
                return Ok(0);
            }
            "COMMIT" | "END" => {
                self.commit().await?;
                return Ok(0);
            }
            "ROLLBACK"
                if !(upper.starts_with("ROLLBACK TO")
                    || upper.starts_with("ROLLBACK WORK TO")
                    || upper.contains(" TO SAVEPOINT")) =>
            {
                self.rollback().await?;
                return Ok(0);
            }
            _ => {}
        }
        if sql_is_write(trimmed) {
            self.ensure_tx().await?;
        }
        self.raw_execute_simple(trimmed).await
    }

    pub async fn execute(&mut self, sql: &str, params: Vec<SqlVal>) -> CoreResult<u64> {
        if sql_is_write(sql) {
            self.ensure_tx().await?;
        }
        match self.inner_mut() {
            ConnInner::Pg(c) => {
                let translated = translate_pg(sql);
                let mut q = sqlx::query::<Postgres>(sqlx::AssertSqlSafe(translated));
                for p in params {
                    q = bind_pg(q, p);
                }
                let res = q
                    .execute(&mut **c)
                    .await
                    .map_err(|e| CoreError::Db(format!("pg execute: {e} ({sql})")))?;
                Ok(res.rows_affected())
            }
            ConnInner::Sqlite(c) => {
                let mut q = sqlx::query::<Sqlite>(sqlx::AssertSqlSafe(sql));
                for p in params {
                    q = bind_sqlite(q, p);
                }
                let res = q
                    .execute(&mut **c)
                    .await
                    .map_err(|e| CoreError::Db(format!("sqlite execute: {e} ({sql})")))?;
                Ok(res.rows_affected())
            }
        }
    }

    pub async fn query_all(&mut self, sql: &str, params: Vec<SqlVal>) -> CoreResult<Vec<DbRow>> {
        if sql_is_write(sql) {
            self.ensure_tx().await?;
        }
        match self.inner_mut() {
            ConnInner::Pg(c) => {
                let translated = translate_pg(sql);
                let mut q = sqlx::query::<Postgres>(sqlx::AssertSqlSafe(translated));
                for p in params {
                    q = bind_pg(q, p);
                }
                let rows = q
                    .fetch_all(&mut **c)
                    .await
                    .map_err(|e| CoreError::Db(format!("pg query: {e} ({sql})")))?;
                let mut out = Vec::with_capacity(rows.len());
                for row in &rows {
                    out.push(decode_pg_row(row)?);
                }
                Ok(out)
            }
            ConnInner::Sqlite(c) => {
                let mut q = sqlx::query::<Sqlite>(sqlx::AssertSqlSafe(sql));
                for p in params {
                    q = bind_sqlite(q, p);
                }
                let rows = q
                    .fetch_all(&mut **c)
                    .await
                    .map_err(|e| CoreError::Db(format!("sqlite query: {e} ({sql})")))?;
                let mut out = Vec::with_capacity(rows.len());
                for row in &rows {
                    out.push(decode_sqlite_row(row)?);
                }
                Ok(out)
            }
        }
    }

    pub async fn query_one(&mut self, sql: &str, params: Vec<SqlVal>) -> CoreResult<Option<DbRow>> {
        if sql_is_write(sql) {
            self.ensure_tx().await?;
        }
        match self.inner_mut() {
            ConnInner::Pg(c) => {
                let translated = translate_pg(sql);
                let mut q = sqlx::query::<Postgres>(sqlx::AssertSqlSafe(translated));
                for p in params {
                    q = bind_pg(q, p);
                }
                let row = q
                    .fetch_optional(&mut **c)
                    .await
                    .map_err(|e| CoreError::Db(format!("pg query_one: {e} ({sql})")))?;
                match row {
                    Some(r) => Ok(Some(decode_pg_row(&r)?)),
                    None => Ok(None),
                }
            }
            ConnInner::Sqlite(c) => {
                let mut q = sqlx::query::<Sqlite>(sqlx::AssertSqlSafe(sql));
                for p in params {
                    q = bind_sqlite(q, p);
                }
                let row = q
                    .fetch_optional(&mut **c)
                    .await
                    .map_err(|e| CoreError::Db(format!("sqlite query_one: {e} ({sql})")))?;
                match row {
                    Some(r) => Ok(Some(decode_sqlite_row(&r)?)),
                    None => Ok(None),
                }
            }
        }
    }

    pub async fn query_scalar_i64(
        &mut self,
        sql: &str,
        params: Vec<SqlVal>,
    ) -> CoreResult<Option<i64>> {
        let row = self.query_one(sql, params).await?;
        Ok(row.and_then(|r| r.int("v").or_else(|| r.values().find_map(|v| v.as_i64()))))
    }

    pub async fn insert(&mut self, sql: &str, params: Vec<SqlVal>) -> CoreResult<i64> {
        let row = self
            .query_one(sql, params)
            .await?
            .ok_or_else(|| CoreError::Db("insert returned no row".to_string()))?;
        row.get("id")
            .and_then(|v| v.as_i64())
            .or_else(|| row.values().find_map(|v| v.as_i64()))
            .ok_or_else(|| CoreError::Db("insert returned no id".to_string()))
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if !self.in_tx {
            return;
        }
        self.in_tx = false;
        let Some(mut inner) = self.inner.take() else {
            return;
        };
        tracing::warn!("Conn dropped with an active transaction; rolling back");
        if self.is_memory_sqlite {
            // Closing the sole connection of an in-memory SQLite DB wipes its schema.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let ConnInner::Sqlite(c) = &mut inner {
                        let _ = c.execute(sqlx::AssertSqlSafe("ROLLBACK")).await;
                    }
                });
                return;
            }
        }
        // For PostgreSQL and file-backed SQLite, close the connection so the
        // backend rolls back deterministically without detached tasks.
        match &mut inner {
            ConnInner::Pg(c) => c.close_on_drop(),
            ConnInner::Sqlite(c) => c.close_on_drop(),
        }
    }
}

/// Atomically upsert a JSON value into `app_settings` (`ON CONFLICT (key)`).
pub async fn upsert_setting(conn: &mut Conn, key: &str, value: &Value) -> CoreResult<()> {
    let now = crate::timeutils::db_now();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        vec![
            SqlVal::Text(key.to_string()),
            SqlVal::Json(value.clone()),
            SqlVal::DateTime(now),
            SqlVal::DateTime(now),
        ],
    )
    .await?;
    Ok(())
}

fn strip_leading_sql_comments(sql: &str) -> &str {
    let mut s = sql;
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map(|(_, r)| r).unwrap_or("");
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map(|(_, r)| r).unwrap_or("");
        } else {
            return s;
        }
    }
}

fn first_sql_keyword(sql: &str) -> String {
    strip_leading_sql_comments(sql)
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_ascii_uppercase()
}

/// True for statements that mutate data or schema (and must autobegin a
/// transaction). Pure SELECT/SHOW/EXPLAIN/etc. stay outside a transaction.
pub fn sql_is_write(sql: &str) -> bool {
    let keyword = first_sql_keyword(sql);
    match keyword.as_str() {
        "SELECT" | "SHOW" | "EXPLAIN" | "VALUES" | "TABLE" => false,
        "WITH" => {
            // A CTE can end in SELECT or in INSERT/UPDATE/DELETE. Scan tokens
            // outside comments, string literals, and quoted identifiers.
            let s = strip_leading_sql_comments(sql);
            let mut tokens: Vec<String> = Vec::new();
            let mut cur = String::new();
            let mut in_single = false;
            let mut in_double = false;
            let mut chars = s.chars().peekable();
            while let Some(ch) = chars.next() {
                if !in_single && !in_double && ch == '-' && chars.peek() == Some(&'-') {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                if !in_single && !in_double && ch == '/' && chars.peek() == Some(&'*') {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
                if ch == '\'' && !in_double {
                    if in_single && chars.peek() == Some(&'\'') {
                        chars.next();
                        continue;
                    }
                    in_single = !in_single;
                    continue;
                }
                if ch == '"' && !in_single {
                    in_double = !in_double;
                    continue;
                }
                if in_single || in_double {
                    continue;
                }
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    cur.push(ch.to_ascii_uppercase());
                } else if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            if !cur.is_empty() {
                tokens.push(cur);
            }
            tokens.iter().any(|t| {
                matches!(
                    t.as_str(),
                    "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "MERGE"
                )
            })
        }
        _ => true,
    }
}

/// Match a PostgreSQL dollar-quote delimiter (`$$` or `$tag$`) starting at
/// the beginning of `s`, returning the full delimiter if valid.
pub(crate) fn dollar_quote_tag(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    if bytes.get(1) == Some(&b'$') {
        return Some(&s[..2]);
    }
    let mut i = 1;
    let first = *bytes.get(i)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' {
            return Some(&s[..=i]);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        i += 1;
    }
    None
}

/// PostgreSQL session startup parameters applied to every pooled connection.
pub fn postgres_startup_options(settings: &DbSettings) -> Vec<(&'static str, String)> {
    vec![
        ("timezone", "UTC".to_string()),
        (
            "statement_timeout",
            settings.statement_timeout_ms.to_string(),
        ),
    ]
}

/// Rewrite `?` positional placeholders to PostgreSQL `$1..$N`, preserving
/// string literals, quoted identifiers, SQL comments, dollar-quoted strings,
/// and JSONB operators (`?|`, `?&`).
pub fn translate_pg(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 8);
    let mut idx = 0usize;
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &sql[i..];
        if let Some(tag) = dollar_quote_tag(rest) {
            out.push_str(tag);
            i += tag.len();
            if let Some(end_rel) = sql[i..].find(tag) {
                let end = i + end_rel + tag.len();
                out.push_str(&sql[i..end]);
                i = end;
            } else {
                out.push_str(&sql[i..]);
                break;
            }
            continue;
        }
        let ch = rest.chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();
        if ch == '-' && sql[i + ch_len..].starts_with('-') {
            if let Some(nl) = sql[i..].find('\n') {
                let end = i + nl + 1;
                out.push_str(&sql[i..end]);
                i = end;
            } else {
                out.push_str(&sql[i..]);
                break;
            }
        } else if ch == '/' && sql[i + ch_len..].starts_with('*') {
            out.push_str("/*");
            i += 2;
            if let Some(close) = sql[i..].find("*/") {
                let end = i + close + 2;
                out.push_str(&sql[i..end]);
                i = end;
            } else {
                out.push_str(&sql[i..]);
                break;
            }
        } else if ch == '\'' {
            out.push(ch);
            i += ch_len;
            while i < bytes.len() {
                let c = sql[i..].chars().next().unwrap_or('\0');
                let cl = c.len_utf8();
                out.push(c);
                i += cl;
                if c == '\'' {
                    if sql[i..].starts_with('\'') {
                        out.push('\'');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        } else if ch == '"' {
            out.push(ch);
            i += ch_len;
            while i < bytes.len() {
                let c = sql[i..].chars().next().unwrap_or('\0');
                let cl = c.len_utf8();
                out.push(c);
                i += cl;
                if c == '"' {
                    if sql[i..].starts_with('"') {
                        out.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        } else if ch == '?' {
            let next = sql[i + ch_len..].chars().next();
            if matches!(next, Some('|') | Some('&')) {
                out.push('?');
                out.push(next.unwrap_or(' '));
                i += ch_len + 1;
            } else {
                idx += 1;
                out.push_str(&format!("${idx}"));
                i += ch_len;
            }
        } else {
            out.push(ch);
            i += ch_len;
        }
    }
    out
}

#[derive(Debug, Clone)]
pub enum SqlVal {
    NullText,
    NullInt,
    NullFloat,
    NullBool,
    NullJson,
    NullDate,
    NullDateTime,
    NullBytes,
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Json(Value),
    Date(Date),
    DateTime(DateTime),
    Bytes(Vec<u8>),
}

impl SqlVal {
    pub fn json_opt(v: Option<Value>) -> SqlVal {
        match v {
            Some(v) => SqlVal::Json(v),
            None => SqlVal::NullJson,
        }
    }
    pub fn text_opt(v: Option<String>) -> SqlVal {
        match v {
            Some(v) => SqlVal::Text(v),
            None => SqlVal::NullText,
        }
    }
    pub fn date_opt(v: Option<Date>) -> SqlVal {
        match v {
            Some(v) => SqlVal::Date(v),
            None => SqlVal::NullDate,
        }
    }
    pub fn datetime_opt(v: Option<DateTime>) -> SqlVal {
        match v {
            Some(v) => SqlVal::DateTime(v),
            None => SqlVal::NullDateTime,
        }
    }
    pub fn float_opt(v: Option<f64>) -> SqlVal {
        match v {
            Some(v) => SqlVal::Float(v),
            None => SqlVal::NullFloat,
        }
    }
    pub fn int_opt(v: Option<i64>) -> SqlVal {
        match v {
            Some(v) => SqlVal::Int(v),
            None => SqlVal::NullInt,
        }
    }
    pub fn bool_opt(v: Option<bool>) -> SqlVal {
        match v {
            Some(v) => SqlVal::Bool(v),
            None => SqlVal::NullBool,
        }
    }
}

impl From<&str> for SqlVal {
    fn from(v: &str) -> Self {
        SqlVal::Text(v.to_string())
    }
}
impl From<String> for SqlVal {
    fn from(v: String) -> Self {
        SqlVal::Text(v)
    }
}
impl From<&String> for SqlVal {
    fn from(v: &String) -> Self {
        SqlVal::Text(v.clone())
    }
}
impl From<i64> for SqlVal {
    fn from(v: i64) -> Self {
        SqlVal::Int(v)
    }
}
impl From<i32> for SqlVal {
    fn from(v: i32) -> Self {
        SqlVal::Int(v as i64)
    }
}
impl From<u32> for SqlVal {
    fn from(v: u32) -> Self {
        SqlVal::Int(v as i64)
    }
}
impl From<usize> for SqlVal {
    fn from(v: usize) -> Self {
        SqlVal::Int(v as i64)
    }
}
impl From<f64> for SqlVal {
    fn from(v: f64) -> Self {
        SqlVal::Float(v)
    }
}
impl From<f32> for SqlVal {
    fn from(v: f32) -> Self {
        SqlVal::Float(v as f64)
    }
}
impl From<bool> for SqlVal {
    fn from(v: bool) -> Self {
        SqlVal::Bool(v)
    }
}
impl From<Value> for SqlVal {
    fn from(v: Value) -> Self {
        SqlVal::Json(v)
    }
}
impl From<&Value> for SqlVal {
    fn from(v: &Value) -> Self {
        SqlVal::Json(v.clone())
    }
}
impl From<Date> for SqlVal {
    fn from(v: Date) -> Self {
        SqlVal::Date(v)
    }
}
impl From<DateTime> for SqlVal {
    fn from(v: DateTime) -> Self {
        SqlVal::DateTime(v)
    }
}
impl From<Vec<u8>> for SqlVal {
    fn from(v: Vec<u8>) -> Self {
        SqlVal::Bytes(v)
    }
}
impl From<&[u8]> for SqlVal {
    fn from(v: &[u8]) -> Self {
        SqlVal::Bytes(v.to_vec())
    }
}
impl From<Option<String>> for SqlVal {
    fn from(v: Option<String>) -> Self {
        SqlVal::text_opt(v)
    }
}
impl From<Option<&str>> for SqlVal {
    fn from(v: Option<&str>) -> Self {
        SqlVal::text_opt(v.map(|s| s.to_string()))
    }
}
impl From<Option<i64>> for SqlVal {
    fn from(v: Option<i64>) -> Self {
        SqlVal::int_opt(v)
    }
}
impl From<Option<i32>> for SqlVal {
    fn from(v: Option<i32>) -> Self {
        SqlVal::int_opt(v.map(|x| x as i64))
    }
}
impl From<Option<f64>> for SqlVal {
    fn from(v: Option<f64>) -> Self {
        SqlVal::float_opt(v)
    }
}
impl From<Option<bool>> for SqlVal {
    fn from(v: Option<bool>) -> Self {
        SqlVal::bool_opt(v)
    }
}
impl From<Option<Value>> for SqlVal {
    fn from(v: Option<Value>) -> Self {
        SqlVal::json_opt(v)
    }
}
impl From<Option<Date>> for SqlVal {
    fn from(v: Option<Date>) -> Self {
        SqlVal::date_opt(v)
    }
}
impl From<Option<DateTime>> for SqlVal {
    fn from(v: Option<DateTime>) -> Self {
        SqlVal::datetime_opt(v)
    }
}

fn bind_pg<'q>(
    q: sqlx::query::Query<'q, Postgres, sqlx::postgres::PgArguments>,
    v: SqlVal,
) -> sqlx::query::Query<'q, Postgres, sqlx::postgres::PgArguments> {
    use sqlx::types::Json;
    match v {
        SqlVal::NullText => q.bind(Option::<String>::None),
        SqlVal::NullInt => q.bind(Option::<i64>::None),
        SqlVal::NullFloat => q.bind(Option::<f64>::None),
        SqlVal::NullBool => q.bind(Option::<bool>::None),
        SqlVal::NullJson => q.bind(Option::<Json<Value>>::None),
        SqlVal::NullDate => q.bind(Option::<PgDate>::None),
        SqlVal::NullDateTime => q.bind(Option::<PgTimestamp>::None),
        SqlVal::NullBytes => q.bind(Option::<Vec<u8>>::None),
        SqlVal::Text(s) => q.bind(s),
        SqlVal::Int(i) => q.bind(i),
        SqlVal::Float(f) => q.bind(f),
        SqlVal::Bool(b) => q.bind(b),
        SqlVal::Json(j) => q.bind(Json(j)),
        SqlVal::Date(d) => q.bind(PgDate(d)),
        SqlVal::DateTime(d) => q.bind(PgTimestamp(d)),
        SqlVal::Bytes(b) => q.bind(b),
    }
}

fn bind_sqlite<'q>(
    q: sqlx::query::Query<'q, Sqlite, sqlx::sqlite::SqliteArguments>,
    v: SqlVal,
) -> sqlx::query::Query<'q, Sqlite, sqlx::sqlite::SqliteArguments> {
    match v {
        SqlVal::NullText | SqlVal::NullJson | SqlVal::NullDate | SqlVal::NullDateTime => {
            q.bind(Option::<String>::None)
        }
        SqlVal::NullInt => q.bind(Option::<i64>::None),
        SqlVal::NullFloat => q.bind(Option::<f64>::None),
        SqlVal::NullBool => q.bind(Option::<bool>::None),
        SqlVal::NullBytes => q.bind(Option::<Vec<u8>>::None),
        SqlVal::Text(s) => q.bind(s),
        SqlVal::Int(i) => q.bind(i),
        SqlVal::Float(f) => q.bind(f),
        SqlVal::Bool(b) => q.bind(b),
        SqlVal::Json(j) => q.bind(j.to_string()),
        SqlVal::Date(d) => q.bind(crate::timeutils::format_date(d)),
        SqlVal::DateTime(d) => q.bind(format_sqlite_datetime(d)),
        SqlVal::Bytes(b) => q.bind(b),
    }
}

pub fn format_sqlite_datetime(d: DateTime) -> String {
    if d.subsec_nanosecond() == 0 {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            d.year(),
            d.month(),
            d.day(),
            d.hour(),
            d.minute(),
            d.second()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
            d.year(),
            d.month(),
            d.day(),
            d.hour(),
            d.minute(),
            d.second(),
            d.subsec_nanosecond() / 1000
        )
    }
}

fn format_pg_naive_datetime(d: DateTime) -> String {
    if d.subsec_nanosecond() == 0 {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            d.year(),
            d.month(),
            d.day(),
            d.hour(),
            d.minute(),
            d.second()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}",
            d.year(),
            d.month(),
            d.day(),
            d.hour(),
            d.minute(),
            d.second(),
            d.subsec_nanosecond() / 1000
        )
    }
}

pub type DbRow = Map<String, Value>;

fn decode_pg_row(row: &PgRow) -> CoreResult<DbRow> {
    let mut map = Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let name = col.name().to_string();
        let ti = col.type_info();
        let tname = ti.name();
        let raw = row
            .try_get_raw(i)
            .map_err(|e| CoreError::Db(format!("pg raw col {name}: {e}")))?;
        let val = if raw.is_null() {
            Value::Null
        } else {
            match decode_pg_value(row, i, tname) {
                Some(v) => v,
                None => {
                    tracing::warn!(
                        column = %name,
                        pg_type = %tname,
                        "failed to decode PostgreSQL column; falling back to NULL"
                    );
                    Value::Null
                }
            }
        };
        map.insert(name, val);
    }
    Ok(map)
}

fn decode_pg_value(row: &PgRow, i: usize, tname: &str) -> Option<Value> {
    match tname {
        "BOOL" => row.try_get::<bool, _>(i).ok().map(Value::Bool),
        "INT2" => row.try_get::<i16, _>(i).ok().map(|v| serde_json::json!(v)),
        "INT4" => row.try_get::<i32, _>(i).ok().map(|v| serde_json::json!(v)),
        "INT8" => row.try_get::<i64, _>(i).ok().map(|v| serde_json::json!(v)),
        "FLOAT4" => row
            .try_get::<f32, _>(i)
            .ok()
            .map(|v| serde_json::json!(v as f64)),
        "FLOAT8" => row.try_get::<f64, _>(i).ok().map(|v| serde_json::json!(v)),
        "NUMERIC" => row.try_get::<f64, _>(i).ok().map(|v| serde_json::json!(v)),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "CITEXT" => {
            row.try_get::<String, _>(i).ok().map(Value::String)
        }
        "JSON" | "JSONB" => row
            .try_get::<sqlx::types::Json<Value>, _>(i)
            .ok()
            .map(|j| j.0),
        "DATE" => row
            .try_get::<PgDate, _>(i)
            .ok()
            .map(|d| Value::String(crate::timeutils::format_date(d.0))),
        "TIMESTAMP" => row
            .try_get::<PgTimestamp, _>(i)
            .ok()
            .map(|d| Value::String(format_pg_naive_datetime(d.0))),
        "TIMESTAMPTZ" => row
            .try_get::<PgTimestamptz, _>(i)
            .ok()
            .map(|d| Value::String(format_pg_naive_datetime(TimeZone::UTC.to_datetime(d.0)))),
        "BYTEA" => row
            .try_get::<Vec<u8>, _>(i)
            .ok()
            .map(|b| Value::String(base64::engine::general_purpose::STANDARD.encode(b))),
        "UUID" => row
            .try_get::<uuid::Uuid, _>(i)
            .ok()
            .map(|u| Value::String(u.to_string())),
        "TIME" => row.try_get::<PgTime, _>(i).ok().map(|t| {
            Value::String(format!(
                "{:02}:{:02}:{:02}",
                t.0.hour(),
                t.0.minute(),
                t.0.second()
            ))
        }),
        _ => {
            if let Ok(s) = row.try_get::<String, _>(i) {
                Some(Value::String(s))
            } else if let Ok(v) = row.try_get::<i64, _>(i) {
                Some(serde_json::json!(v))
            } else if let Ok(v) = row.try_get::<f64, _>(i) {
                Some(serde_json::json!(v))
            } else if let Ok(v) = row.try_get::<bool, _>(i) {
                Some(Value::Bool(v))
            } else {
                None
            }
        }
    }
}

fn decode_sqlite_row(row: &SqliteRow) -> CoreResult<DbRow> {
    let mut map = Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let name = col.name().to_string();
        let declared = col.type_info().name().to_string();
        let raw = row
            .try_get_raw(i)
            .map_err(|e| CoreError::Db(format!("sqlite raw col {name}: {e}")))?;
        if raw.is_null() {
            map.insert(name, Value::Null);
            continue;
        }
        let runtime = raw.type_info().name().to_string();
        let val = match declared.as_str() {
            "BOOLEAN" | "BOOL" => row
                .try_get::<i64, _>(i)
                .map(|v| Value::Bool(v != 0))
                .unwrap_or(Value::Null),
            "DATE" | "DATETIME" | "TIMESTAMP" | "TIME" => row
                .try_get::<String, _>(i)
                .map(Value::String)
                .unwrap_or(Value::Null),
            _ => match runtime.as_str() {
                "INTEGER" | "INT4" => row
                    .try_get::<i64, _>(i)
                    .map(|v| serde_json::json!(v))
                    .unwrap_or(Value::Null),
                "REAL" => row
                    .try_get::<f64, _>(i)
                    .map(|v| serde_json::json!(v))
                    .unwrap_or(Value::Null),
                "BLOB" => row
                    .try_get::<Vec<u8>, _>(i)
                    .map(|b| Value::String(base64::engine::general_purpose::STANDARD.encode(b)))
                    .unwrap_or(Value::Null),
                _ => row
                    .try_get::<String, _>(i)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            },
        };
        map.insert(name, val);
    }
    Ok(map)
}

pub trait DbRowHelpers {
    fn v(&self, key: &str) -> Option<&Value>;
    fn str(&self, key: &str) -> Option<String>;
    fn opt_str(&self, key: &str) -> Option<String>;
    fn int(&self, key: &str) -> Option<i64>;
    fn opt_int(&self, key: &str) -> Option<i64>;
    fn float(&self, key: &str) -> Option<f64>;
    fn opt_float(&self, key: &str) -> Option<f64>;
    fn boolean(&self, key: &str) -> Option<bool>;
    fn opt_bool(&self, key: &str) -> Option<bool>;
    fn json(&self, key: &str) -> Option<Value>;
    fn opt_json(&self, key: &str) -> Option<Value>;
    fn date(&self, key: &str) -> Option<Date>;
    fn opt_date(&self, key: &str) -> Option<Date>;
    fn datetime(&self, key: &str) -> Option<DateTime>;
    fn opt_datetime(&self, key: &str) -> Option<DateTime>;
    fn bytes(&self, key: &str) -> Option<Vec<u8>>;
    fn to_value(&self) -> Value;
    fn without_nulls(&self) -> Value;
}

fn val_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn val_to_opt_string(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(x) => val_to_string(x),
    }
}

fn val_to_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s
            .parse::<i64>()
            .ok()
            .or_else(|| s.parse::<f64>().ok().map(|f| f as i64)),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn val_to_float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn val_to_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|i| i != 0),
        Value::String(s) => match s.as_str() {
            "true" | "t" | "1" => Some(true),
            "false" | "f" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

impl DbRowHelpers for DbRow {
    fn v(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
    fn str(&self, key: &str) -> Option<String> {
        self.get(key).and_then(val_to_string)
    }
    fn opt_str(&self, key: &str) -> Option<String> {
        val_to_opt_string(self.get(key))
    }
    fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(val_to_int)
    }
    fn opt_int(&self, key: &str) -> Option<i64> {
        self.get(key).filter(|v| !v.is_null()).and_then(val_to_int)
    }
    fn float(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(val_to_float)
    }
    fn opt_float(&self, key: &str) -> Option<f64> {
        self.get(key)
            .filter(|v| !v.is_null())
            .and_then(val_to_float)
    }
    fn boolean(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(val_to_bool)
    }
    fn opt_bool(&self, key: &str) -> Option<bool> {
        self.get(key).filter(|v| !v.is_null()).and_then(val_to_bool)
    }
    fn json(&self, key: &str) -> Option<Value> {
        match self.get(key)? {
            Value::Null => None,
            Value::String(s) => serde_json::from_str(s)
                .ok()
                .or_else(|| Some(Value::String(s.clone()))),
            other => Some(other.clone()),
        }
    }
    fn opt_json(&self, key: &str) -> Option<Value> {
        match self.get(key) {
            None | Some(Value::Null) => None,
            _ => self.json(key),
        }
    }
    fn date(&self, key: &str) -> Option<Date> {
        self.opt_date(key)
    }
    fn opt_date(&self, key: &str) -> Option<Date> {
        let s = self.opt_str(key)?;
        crate::timeutils::parse_date(&s)
    }
    fn datetime(&self, key: &str) -> Option<DateTime> {
        self.opt_datetime(key)
    }
    fn opt_datetime(&self, key: &str) -> Option<DateTime> {
        let s = self.opt_str(key)?;
        crate::timeutils::parse_datetime(&s)
    }
    fn bytes(&self, key: &str) -> Option<Vec<u8>> {
        let s = self.str(key)?;
        base64::engine::general_purpose::STANDARD.decode(s).ok()
    }
    fn to_value(&self) -> Value {
        Value::Object(self.clone())
    }
    fn without_nulls(&self) -> Value {
        let mut m = Map::new();
        for (k, v) in self {
            if !v.is_null() {
                m.insert(k.clone(), v.clone());
            }
        }
        Value::Object(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datetime_formats_preserve_fractional_seconds() {
        let whole = Date::constant(2026, 3, 29).at(3, 30, 0, 0);
        assert_eq!(format_sqlite_datetime(whole), "2026-03-29 03:30:00");
        assert_eq!(format_pg_naive_datetime(whole), "2026-03-29T03:30:00");

        let fractional = Date::constant(2026, 3, 29).at(3, 30, 0, 123_456_000);
        assert_eq!(
            format_sqlite_datetime(fractional),
            "2026-03-29 03:30:00.123456"
        );
        assert_eq!(
            format_pg_naive_datetime(fractional),
            "2026-03-29T03:30:00.123456"
        );
    }

    #[test]
    fn pg_epoch_constant_matches_utc_2000_01_01() {
        assert_eq!(
            crate::timeutils::as_utc(PG_EPOCH_DATETIME),
            PG_EPOCH_TIMESTAMP
        );
    }

    #[test]
    fn pg_date_binary_and_text_roundtrip() {
        let cases = [
            (Date::constant(1970, 1, 1), -10_957i32, "1970-01-01"),
            (Date::constant(1999, 12, 31), -1i32, "1999-12-31"),
            (Date::constant(2000, 1, 1), 0i32, "2000-01-01"),
            (Date::constant(2000, 2, 29), 59i32, "2000-02-29"),
            (Date::constant(2024, 2, 29), 8_825i32, "2024-02-29"),
            (Date::constant(2026, 12, 15), 9_845i32, "2026-12-15"),
        ];
        for (date, expected_days, text) in cases {
            let mut buf = PgArgumentBuffer::default();
            let is_null = Encode::<Postgres>::encode_by_ref(&PgDate(date), &mut buf).unwrap();
            assert!(matches!(is_null, IsNull::No));
            assert_eq!(buf.as_slice(), &expected_days.to_be_bytes());
            let decoded_bin = PgDate::decode_binary(expected_days).unwrap();
            assert_eq!(decoded_bin.0, date);
            let decoded_txt = PgDate::decode_text(text).unwrap();
            assert_eq!(decoded_txt.0, date);
        }
    }

    #[test]
    fn pg_timestamp_binary_and_text_roundtrip() {
        let cases = [
            (
                Date::constant(1999, 12, 31).at(23, 59, 59, 500_000_000),
                -500_000i64,
                "1999-12-31 23:59:59.5",
            ),
            (
                Date::constant(2000, 1, 1).at(0, 0, 0, 0),
                0i64,
                "2000-01-01 00:00:00",
            ),
            (
                Date::constant(2000, 2, 29).at(12, 34, 56, 789_012_000),
                59 * MICROS_PER_DAY + (12 * 3600 + 34 * 60 + 56) * 1_000_000 + 789_012,
                "2000-02-29 12:34:56.789012",
            ),
            (
                Date::constant(2026, 3, 29).at(3, 30, 0, 123_456_000),
                9_584 * MICROS_PER_DAY + (3 * 3600 + 30 * 60) * 1_000_000 + 123_456,
                "2026-03-29 03:30:00.123456+00",
            ),
        ];
        for (dt, expected_us, text) in cases {
            let mut buf = PgArgumentBuffer::default();
            let is_null = Encode::<Postgres>::encode_by_ref(&PgTimestamp(dt), &mut buf).unwrap();
            assert!(matches!(is_null, IsNull::No));
            assert_eq!(buf.as_slice(), &expected_us.to_be_bytes());
            assert_eq!(PgTimestamp::decode_binary(expected_us).unwrap().0, dt);
            assert_eq!(PgTimestamp::decode_text(text).unwrap().0, dt);
        }
    }

    #[test]
    fn pg_timestamptz_binary_and_text_roundtrip() {
        let cases = [
            (
                "1999-12-31T23:59:59.500000Z".parse::<Timestamp>().unwrap(),
                -500_000i64,
                "1999-12-31 23:59:59.5+00",
            ),
            (
                "2000-01-01T00:00:00Z".parse::<Timestamp>().unwrap(),
                0i64,
                "2000-01-01 00:00:00+00",
            ),
            (
                "2026-03-29T03:30:00.123456Z".parse::<Timestamp>().unwrap(),
                9_584 * MICROS_PER_DAY + (3 * 3600 + 30 * 60) * 1_000_000 + 123_456,
                "2026-03-29 06:30:00.123456+03",
            ),
        ];
        for (ts, expected_us, text) in cases {
            let mut buf = PgArgumentBuffer::default();
            let is_null = Encode::<Postgres>::encode_by_ref(&PgTimestamptz(ts), &mut buf).unwrap();
            assert!(matches!(is_null, IsNull::No));
            assert_eq!(buf.as_slice(), &expected_us.to_be_bytes());
            assert_eq!(PgTimestamptz::decode_binary(expected_us).unwrap().0, ts);
            assert_eq!(PgTimestamptz::decode_text(text).unwrap().0, ts);
        }
    }

    #[test]
    fn pg_time_binary_and_text_roundtrip() {
        let cases = [
            (Time::constant(0, 0, 0, 0), 0i64, "00:00:00"),
            (
                Time::constant(22, 15, 0, 123_456_000),
                (22 * 3600 + 15 * 60) * 1_000_000 + 123_456,
                "22:15:00.123456",
            ),
            (
                Time::constant(23, 59, 59, 999_999_000),
                MICROS_PER_DAY - 1,
                "23:59:59.999999",
            ),
        ];
        for (t, expected_us, text) in cases {
            let mut buf = PgArgumentBuffer::default();
            let is_null = Encode::<Postgres>::encode_by_ref(&PgTime(t), &mut buf).unwrap();
            assert!(matches!(is_null, IsNull::No));
            assert_eq!(buf.as_slice(), &expected_us.to_be_bytes());
            assert_eq!(PgTime::decode_binary(expected_us).unwrap().0, t);
            assert_eq!(PgTime::decode_text(text).unwrap().0, t);
        }
        assert!(PgTime::decode_binary(-1).is_err());
        assert!(PgTime::decode_binary(MICROS_PER_DAY).is_err());
    }

    #[test]
    fn translate_pg_skips_comments_dollar_quotes_and_jsonb_ops() {
        let sql = "SELECT ? -- is this ?\n/* or ? */ , $$keep ? here$$, data ?| array['a'], data ?& array['b'], $tag$x?y$tag$, 'a?b', ?";
        let out = translate_pg(sql);
        assert_eq!(
            out,
            "SELECT $1 -- is this ?\n/* or ? */ , $$keep ? here$$, data ?| array['a'], data ?& array['b'], $tag$x?y$tag$, 'a?b', $2"
        );
    }

    #[test]
    fn sql_is_write_ignores_comments_inside_cte() {
        assert!(!sql_is_write(
            "WITH x AS (SELECT 1 /* INSERT */ -- DELETE\n) SELECT * FROM x"
        ));
        assert!(sql_is_write(
            "WITH x AS (DELETE FROM foo RETURNING id) SELECT * FROM x"
        ));
    }
}
