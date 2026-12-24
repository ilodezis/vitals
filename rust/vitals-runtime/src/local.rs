//! A separate embedded store lets locks and limits work inside a Vitals transaction.
use sqlx::{sqlite::SqlitePoolOptions, SqlitePool};
use std::collections::HashMap;
use vitals_core::timeutils::now_utc;

#[derive(Clone)]
pub struct Local(SqlitePool);
fn now() -> i64 {
    now_utc().as_millisecond()
}
fn expires(ttl: u64) -> i64 {
    now().saturating_add(i64::try_from(ttl.saturating_mul(1000)).unwrap_or(i64::MAX))
}
impl Local {
    pub async fn open(url: &str) -> Result<Self, String> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .connect(url)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::raw_sql("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY,v TEXT NOT NULL,expiry INTEGER) WITHOUT ROWID; CREATE INDEX IF NOT EXISTS expiry ON kv(expiry);")
            .execute(&pool).await.map_err(|e|e.to_string())?;
        Ok(Self(pool))
    }
    pub async fn ping(&self) -> bool {
        sqlx::query("DELETE FROM kv WHERE expiry<=?")
            .bind(now())
            .execute(&self.0)
            .await
            .is_ok()
    }
    pub async fn get(&self, k: &str) -> Option<String> {
        sqlx::query_scalar("SELECT v FROM kv WHERE k=? AND (expiry IS NULL OR expiry>?)")
            .bind(k)
            .bind(now())
            .fetch_optional(&self.0)
            .await
            .ok()
            .flatten()
    }
    pub async fn put(&self, k: &str, v: &str, ttl: Option<u64>, nx: bool) -> Result<bool, String> {
        sqlx::query("INSERT INTO kv VALUES(?,?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v,expiry=excluded.expiry WHERE NOT ? OR kv.expiry<=?")
            .bind(k).bind(v).bind(ttl.map(expires)).bind(nx).bind(now()).execute(&self.0).await.map(|r|r.rows_affected()==1).map_err(|e|e.to_string())
    }
    pub async fn del(&self, k: &str, expected: Option<&str>) -> bool {
        sqlx::query(
            "DELETE FROM kv WHERE k=? AND (?2 IS NULL OR v=?2) AND (expiry IS NULL OR expiry>?3)",
        )
        .bind(k)
        .bind(expected)
        .bind(now())
        .execute(&self.0)
        .await
        .is_ok_and(|r| r.rows_affected() == 1)
    }
    pub async fn expire(&self, k: &str, expected: Option<&str>, ttl: u64) -> bool {
        sqlx::query("UPDATE kv SET expiry=?1 WHERE k=?2 AND (?3 IS NULL OR v=?3) AND (expiry IS NULL OR expiry>?4)").bind(expires(ttl)).bind(k).bind(expected).bind(now()).execute(&self.0).await.is_ok_and(|r|r.rows_affected()==1)
    }
    pub async fn incr(&self, k: &str, ttl: u64) -> Result<i64, String> {
        sqlx::query_scalar("INSERT INTO kv VALUES(?1,'1',?2) ON CONFLICT(k) DO UPDATE SET v=CASE WHEN expiry<=?3 THEN 1 ELSE CAST(v AS INTEGER)+1 END,expiry=CASE WHEN expiry IS NULL OR expiry<=?3 THEN ?2 ELSE expiry END RETURNING CAST(v AS INTEGER)")
            .bind(k).bind(expires(ttl)).bind(now()).fetch_one(&self.0).await.map_err(|e|e.to_string())
    }
    pub async fn hash(&self, k: &str) -> HashMap<String, String> {
        self.get(k)
            .await
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub async fn hset(&self, k: &str, fields: &[(&str, &str)], ttl: Option<u64>) -> bool {
        let json = serde_json::json!(fields.iter().copied().collect::<HashMap<_, _>>()).to_string();
        sqlx::query("INSERT INTO kv VALUES(?1,?2,?3) ON CONFLICT(k) DO UPDATE SET v=CASE WHEN expiry<=?4 THEN ?2 ELSE json_patch(v,?2) END,expiry=CASE WHEN expiry<=?4 THEN ?3 ELSE COALESCE(?3,expiry) END")
            .bind(k).bind(json).bind(ttl.map(expires)).bind(now()).execute(&self.0).await.is_ok()
    }
    pub async fn ttl(&self, k: &str) -> Option<i64> {
        sqlx::query_scalar("SELECT CASE WHEN expiry IS NULL THEN -1 ELSE (expiry-?1)/1000 END FROM kv WHERE k=?2 AND (expiry IS NULL OR expiry>?1)")
            .bind(now()).bind(k).fetch_optional(&self.0).await.ok().flatten()
    }
    /// One-time import from a dedicated, quiescent Vitals Redis instance.
    pub async fn import(&self, url: &str) -> Result<usize, Box<dyn std::error::Error>> {
        let mut r = redis::Client::open(url)?
            .get_multiplexed_async_connection()
            .await?;
        let mut tx = self.0.begin().await?;
        if sqlx::query_scalar::<_, i64>("SELECT count(*) FROM kv")
            .fetch_one(&mut *tx)
            .await?
            != 0
        {
            return Err("runtime store not empty".into());
        }
        let keys: Vec<String> = redis::cmd("KEYS").arg("*").query_async(&mut r).await?;
        let mut n = 0;
        for key in keys {
            let kind: String = redis::cmd("TYPE").arg(&key).query_async(&mut r).await?;
            let value = match kind.as_str() {
                "string" => {
                    redis::cmd("GET")
                        .arg(&key)
                        .query_async::<Option<String>>(&mut r)
                        .await
                }
                "hash" => Ok(Some(serde_json::to_string(
                    &redis::cmd("HGETALL")
                        .arg(&key)
                        .query_async::<HashMap<String, String>>(&mut r)
                        .await?,
                )?)),
                "none" => continue,
                _ => return Err("unexpected Redis data type".into()),
            }?;
            let Some(value) = value else { continue };
            let ttl: i64 = redis::cmd("PTTL").arg(&key).query_async(&mut r).await?;
            if ttl == -2 {
                continue;
            }
            sqlx::query("INSERT INTO kv VALUES(?,?,?)")
                .bind(key)
                .bind(value)
                .bind((ttl >= 0).then(|| now() + ttl))
                .execute(&mut *tx)
                .await?;
            n += 1;
        }
        tx.commit().await?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::super::RedisHandle;
    #[tokio::test]
    async fn atomic_leases_hashes_and_limits() {
        let db = RedisHandle::connect("sqlite::memory:").await.unwrap();
        assert!(db.set_nx_ex("lock", "owner", 10).await);
        assert!(!db.set_nx_ex("lock", "other", 10).await);
        assert!(!db.del_if_eq("lock", "other").await);
        assert!(db.expire_if_eq("lock", "owner", 30).await);
        assert!(db.ttl("lock").await.unwrap() > 10);
        assert!(db.del_if_eq("lock", "owner").await);
        assert!(db.hset_with_ttl("hash", &[("f", "one")], 60).await);
        assert!(db.hset("hash", &[("g", "two")]).await);
        assert_eq!(db.hgetall("hash").await.len(), 2);
        assert_eq!(db.incr_ex_result("quota", 30).await.unwrap(), 1);
        assert_eq!(db.incr_ex_result("quota", 30).await.unwrap(), 2);
        assert!(db.expire("quota", 0).await);
        assert_eq!(db.incr_ex_result("quota", 30).await.unwrap(), 1);
    }
}
