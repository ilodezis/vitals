//! Redis-backed station bookkeeping (live cache + poller state).
//!
//! Stores poller state in a native Redis hash at `env:station:{id}` so
//! concurrent field updates never overwrite one another, while retaining a
//! read fallback for legacy JSON-object string values during upgrades.

use serde_json::{Map, Value};
use vitals_runtime::RedisHandle;

pub const LIVE_TTL_S: u64 = 120;
pub const STATION_STATE_TTL_S: u64 = 7 * 24 * 3600;

pub fn live_key(station_id: &str) -> String {
    format!("env:live:{station_id}")
}

pub fn station_key(station_id: &str) -> String {
    format!("env:station:{station_id}")
}

async fn read_legacy_json(redis: &RedisHandle, key: &str) -> Map<String, Value> {
    match redis.get(key).await {
        Some(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        },
        None => Map::new(),
    }
}

/// The station state as string fields (`HGETALL` semantics).
pub async fn hgetall(redis: Option<&RedisHandle>, station_id: &str) -> Map<String, Value> {
    let Some(redis) = redis else {
        return Map::new();
    };
    let key = station_key(station_id);
    let fields = redis.hgetall(&key).await;
    if !fields.is_empty() {
        return fields
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
    }
    read_legacy_json(redis, &key).await
}

pub async fn hget(redis: Option<&RedisHandle>, station_id: &str, field: &str) -> Option<String> {
    let redis = redis?;
    let key = station_key(station_id);
    if let Some(value) = redis.hget(&key, field).await {
        return Some(value);
    }
    read_legacy_json(redis, &key)
        .await
        .get(field)
        .and_then(value_as_string)
}

/// Atomically set individual hash fields; `None` becomes the empty string.
pub async fn hset(
    redis: Option<&RedisHandle>,
    station_id: &str,
    fields: &[(&str, Option<String>)],
) {
    let Some(redis) = redis else { return };
    if fields.is_empty() {
        return;
    }
    let key = station_key(station_id);
    let owned: Vec<(&str, String)> = fields
        .iter()
        .map(|(field, value)| (*field, value.clone().unwrap_or_default()))
        .collect();
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(field, value)| (*field, value.as_str()))
        .collect();
    let _ = redis
        .hset_with_ttl(&key, &borrowed, STATION_STATE_TTL_S)
        .await;
}

fn value_as_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hash_updates_do_not_clobber_sibling_fields() {
        let redis = RedisHandle::memory();
        let (r1, r2) = (redis.clone(), redis.clone());
        let f1 = [("boot", Some("abc".to_string()))];
        let f2 = [("seq", Some("42".to_string()))];
        let ((), ()) = tokio::join!(hset(Some(&r1), "s1", &f1), hset(Some(&r2), "s1", &f2));
        assert_eq!(
            hget(Some(&redis), "s1", "boot").await.as_deref(),
            Some("abc")
        );
        assert_eq!(hget(Some(&redis), "s1", "seq").await.as_deref(), Some("42"));
        let all = hgetall(Some(&redis), "s1").await;
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn legacy_json_string_remains_readable() {
        let redis = RedisHandle::memory();
        redis
            .set(&station_key("s2"), r#"{"boot":"legacy","seq":"7"}"#)
            .await;
        assert_eq!(
            hget(Some(&redis), "s2", "boot").await.as_deref(),
            Some("legacy")
        );
        assert_eq!(
            hgetall(Some(&redis), "s2")
                .await
                .get("seq")
                .and_then(Value::as_str),
            Some("7")
        );
    }
}
