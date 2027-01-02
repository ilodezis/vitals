//! `system_alerts` lifecycle: raise / resolve / override / list_active.
//! Ported from `vitals/services/alerts_service.py`.
//!
//! Rows are returned as `DbRow` maps (`serde_json::Map`), matching the rest of
//! the core database layer; use `DbRowHelpers` for typed access and
//! [`alert_to_json`] for a JSON representation with naive ISO timestamps.

use crate::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use crate::errors::{CoreError, CoreResult};
use crate::timeutils::{db_now, format_db_datetime, local_naive_to_utc, today_local};
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

async fn get_by_id(conn: &mut Conn, alert_id: i64) -> CoreResult<Option<DbRow>> {
    conn.query_one(
        "SELECT * FROM system_alerts WHERE id = ?",
        crate::params![alert_id],
    )
    .await
}

fn required_id(row: &DbRow) -> CoreResult<i64> {
    row.int("id")
        .ok_or_else(|| CoreError::Internal("system_alert row missing id".to_string()))
}

async fn refresh(conn: &mut Conn, alert_id: i64) -> CoreResult<DbRow> {
    get_by_id(conn, alert_id)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("system alert {alert_id}")))
}

fn is_null_field(row: &DbRow, col: &str) -> bool {
    row.v(col).map(|v| v.is_null()).unwrap_or(true)
}

async fn find_active(
    conn: &mut Conn,
    alert_key: &str,
    entity_ref: &str,
) -> CoreResult<Option<DbRow>> {
    conn.query_one(
        "SELECT * FROM system_alerts WHERE alert_key = ? AND entity_ref = ? AND resolved_at IS NULL",
        crate::params![alert_key, entity_ref],
    )
    .await
}

/// True if this alert was already dismissed (resolved) on `on_date` (today by
/// default).
pub async fn was_dismissed_today(
    conn: &mut Conn,
    alert_key: &str,
    entity_ref: &str,
    on_date: Option<Date>,
) -> CoreResult<bool> {
    let today = on_date.unwrap_or_else(today_local);
    let day_start = today.at(0, 0, 0, 0);
    let next_day_start = today
        .tomorrow()
        .map_err(|e| CoreError::Internal(format!("invalid start of next day: {e}")))?
        .at(0, 0, 0, 0);
    let start_utc = TimeZone::UTC.to_datetime(local_naive_to_utc(day_start));
    let end_utc = TimeZone::UTC.to_datetime(local_naive_to_utc(next_day_start));
    let row = conn
        .query_one(
            "SELECT COUNT(*) AS v FROM system_alerts \
             WHERE alert_key = ? AND entity_ref = ? AND resolved_at IS NOT NULL \
               AND resolved_at >= ? AND resolved_at < ?",
            crate::params![alert_key, entity_ref, start_utc, end_utc],
        )
        .await?;
    Ok(row.and_then(|r| r.int("v")).unwrap_or(0) > 0)
}

/// True if this exact `(alert_key, entity_ref)` was ever dismissed.
pub async fn was_ever_dismissed(
    conn: &mut Conn,
    alert_key: &str,
    entity_ref: &str,
) -> CoreResult<bool> {
    let row = conn
        .query_one(
            "SELECT COUNT(*) AS v FROM system_alerts \
             WHERE alert_key = ? AND entity_ref = ? AND resolved_at IS NOT NULL",
            crate::params![alert_key, entity_ref],
        )
        .await?;
    Ok(row.and_then(|r| r.int("v")).unwrap_or(0) > 0)
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Resolve active `alert_key` rows that no longer correspond to the current
/// triggering row.
pub async fn resolve_superseded(
    conn: &mut Conn,
    alert_key: &str,
    keep_entity: Option<&str>,
    marker: Option<&str>,
) -> CoreResult<()> {
    let now = db_now();
    let mut sql = String::from(
        "UPDATE system_alerts SET resolved_at = ? WHERE alert_key = ? AND resolved_at IS NULL",
    );
    let mut params: Vec<SqlVal> = vec![now.into(), alert_key.into()];
    if let Some(keep) = keep_entity {
        sql.push_str(" AND entity_ref <> ?");
        params.push(keep.into());
    }
    if let Some(marker) = marker {
        sql.push_str(" AND (entity_ref = ? OR entity_ref LIKE ? ESCAPE '\\')");
        params.push(marker.into());
        params.push(format!("{}:%", escape_like(marker)).into());
    }
    conn.execute(&sql, params).await?;
    Ok(())
}

/// Raise (or refresh) an active alert. Idempotent while active on
/// `(alert_key, entity_ref)`.
pub async fn raise_alert(
    conn: &mut Conn,
    domain: &str,
    severity: &str,
    message: &str,
    alert_key: &str,
    entity_ref: &str,
    overridden: bool,
) -> CoreResult<DbRow> {
    if let Some(existing) = find_active(conn, alert_key, entity_ref).await? {
        let id = required_id(&existing)?;
        let stamp = overridden && is_null_field(&existing, "override_at");
        let now = db_now();
        if stamp {
            conn.execute(
                "UPDATE system_alerts SET severity = ?, message = ?, override_at = ? WHERE id = ?",
                crate::params![severity, message, now, id],
            )
            .await?;
        } else {
            conn.execute(
                "UPDATE system_alerts SET severity = ?, message = ? WHERE id = ?",
                crate::params![severity, message, id],
            )
            .await?;
        }
        return refresh(conn, id).await;
    }

    let override_at: Option<DateTime> = overridden.then(db_now);
    let id = conn
        .insert(
            "INSERT INTO system_alerts \
             (created_at, domain, severity, message, alert_key, entity_ref, override_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::DateTime(db_now()),
                domain.into(),
                severity.into(),
                message.into(),
                alert_key.into(),
                entity_ref.into(),
                SqlVal::datetime_opt(override_at),
            ],
        )
        .await?;
    refresh(conn, id).await
}

/// Mark exactly the one alert identified by `alert_id` resolved. Returns the
/// target row, or `None` if it doesn't exist.
pub async fn resolve_alert(conn: &mut Conn, alert_id: i64) -> CoreResult<Option<DbRow>> {
    let Some(row) = get_by_id(conn, alert_id).await? else {
        return Ok(None);
    };
    if is_null_field(&row, "resolved_at") {
        let now = db_now();
        conn.execute(
            "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
            crate::params![now, alert_id],
        )
        .await?;
        return Ok(Some(refresh(conn, alert_id).await?));
    }
    Ok(Some(row))
}

/// Resolve the active alert for a `(key, entity)`. No-op if none active.
pub async fn resolve_by_key(
    conn: &mut Conn,
    alert_key: &str,
    entity_ref: &str,
) -> CoreResult<Option<DbRow>> {
    let Some(existing) = find_active(conn, alert_key, entity_ref).await? else {
        return Ok(None);
    };
    let id = required_id(&existing)?;
    let now = db_now();
    conn.execute(
        "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
        crate::params![now, id],
    )
    .await?;
    Ok(Some(refresh(conn, id).await?))
}

/// Stamp `override_at` on an existing alert (the user chose "Save anyway").
pub async fn override_alert(conn: &mut Conn, alert_id: i64) -> CoreResult<Option<DbRow>> {
    let Some(row) = get_by_id(conn, alert_id).await? else {
        return Ok(None);
    };
    if is_null_field(&row, "override_at") {
        let now = db_now();
        conn.execute(
            "UPDATE system_alerts SET override_at = ? WHERE id = ?",
            crate::params![now, alert_id],
        )
        .await?;
        return Ok(Some(refresh(conn, alert_id).await?));
    }
    Ok(Some(row))
}

/// Resolve all active alerts, optionally filtered by domain.
pub async fn resolve_all(conn: &mut Conn, domain: Option<&str>) -> CoreResult<()> {
    let now = db_now();
    match domain {
        Some(domain) => {
            conn.execute(
                "UPDATE system_alerts SET resolved_at = ? WHERE resolved_at IS NULL AND domain = ?",
                crate::params![now, domain],
            )
            .await?;
        }
        None => {
            conn.execute(
                "UPDATE system_alerts SET resolved_at = ? WHERE resolved_at IS NULL",
                crate::params![now],
            )
            .await?;
        }
    }
    Ok(())
}

/// Active (unresolved) alerts, newest first, optionally filtered by domain.
pub async fn list_active(conn: &mut Conn, domain: Option<&str>) -> CoreResult<Vec<DbRow>> {
    match domain {
        Some(domain) => {
            conn.query_all(
                "SELECT * FROM system_alerts WHERE resolved_at IS NULL AND domain = ? \
                 ORDER BY created_at DESC, id DESC",
                crate::params![domain],
            )
            .await
        }
        None => {
            conn.query_all(
                "SELECT * FROM system_alerts WHERE resolved_at IS NULL \
                 ORDER BY created_at DESC, id DESC",
                vec![],
            )
            .await
        }
    }
}

/// True when a severity should stop a save unless overridden.
pub fn is_blocking(severity: &str) -> bool {
    severity == "block"
}

/// JSON representation with naive ISO timestamps (Python `isoformat()` style).
pub fn alert_to_json(row: &DbRow) -> Value {
    let created = row
        .datetime("created_at")
        .map(crate::timeutils::format_datetime);
    let resolved = row
        .datetime("resolved_at")
        .map(crate::timeutils::format_datetime);
    let override_at = row
        .datetime("override_at")
        .map(crate::timeutils::format_datetime);
    json!({
        "id": row.int("id"),
        "domain": row.str("domain"),
        "severity": row.str("severity"),
        "alert_key": row.str("alert_key"),
        "entity_ref": row.opt_str("entity_ref"),
        "message": row.str("message"),
        "created_at": created,
        "resolved_at": resolved,
        "override_at": override_at,
        "overridden": row.datetime("override_at").is_some(),
    })
}

/// The alerts of a few keys read once, for a refresh pass that walks many
/// entities.
pub struct AlertBook {
    keys: HashSet<String>,
    active: HashMap<(String, String), DbRow>,
    dismissed: HashSet<(String, String)>,
}

impl AlertBook {
    pub async fn load<S: AsRef<str>>(conn: &mut Conn, keys: &[S]) -> CoreResult<Self> {
        let keys: HashSet<String> = keys.iter().map(|k| k.as_ref().to_string()).collect();
        let mut active = HashMap::new();
        let mut dismissed = HashSet::new();
        if keys.is_empty() {
            return Ok(Self {
                keys,
                active,
                dismissed,
            });
        }
        let placeholders = vec!["?"; keys.len()].join(", ");
        let key_params: Vec<SqlVal> = keys.iter().map(|k| SqlVal::from(k.as_str())).collect();
        let sql_active = format!(
            "SELECT * FROM system_alerts WHERE alert_key IN ({placeholders}) AND resolved_at IS NULL"
        );
        for row in conn.query_all(&sql_active, key_params.clone()).await? {
            let key = row.opt_str("alert_key").unwrap_or_default();
            let entity = row.opt_str("entity_ref").unwrap_or_default();
            active.insert((key, entity), row);
        }
        let sql_dismissed = format!(
            "SELECT DISTINCT alert_key, entity_ref FROM system_alerts \
             WHERE alert_key IN ({placeholders}) AND resolved_at IS NOT NULL"
        );
        for row in conn.query_all(&sql_dismissed, key_params).await? {
            let key = row.opt_str("alert_key").unwrap_or_default();
            let entity = row.opt_str("entity_ref").unwrap_or_default();
            dismissed.insert((key, entity));
        }
        Ok(Self {
            keys,
            active,
            dismissed,
        })
    }

    fn check(&self, alert_key: &str) -> CoreResult<()> {
        if !self.keys.contains(alert_key) {
            return Err(CoreError::Validation(format!(
                "alert key {alert_key:?} was not loaded into this book"
            )));
        }
        Ok(())
    }

    fn set_resolved_at(row: &mut DbRow, now: DateTime) {
        row.insert(
            "resolved_at".to_string(),
            Value::String(format_db_datetime(now)),
        );
    }

    pub async fn resolve_superseded(
        &mut self,
        conn: &mut Conn,
        alert_key: &str,
        keep_entity: Option<&str>,
        marker: Option<&str>,
    ) -> CoreResult<()> {
        self.check(alert_key)?;
        let now = db_now();
        let to_resolve: Vec<(String, String)> = self
            .active
            .iter()
            .filter(|((key, entity), _)| {
                if key != alert_key {
                    return false;
                }
                if keep_entity == Some(entity.as_str()) {
                    return false;
                }
                if let Some(marker) = marker {
                    return entity == marker || entity.starts_with(&format!("{marker}:"));
                }
                true
            })
            .map(|((key, entity), _)| (key.clone(), entity.clone()))
            .collect();
        for pair in to_resolve {
            let Some(mut row) = self.active.remove(&pair) else {
                continue;
            };
            let id = required_id(&row)?;
            conn.execute(
                "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
                crate::params![now, id],
            )
            .await?;
            Self::set_resolved_at(&mut row, now);
            self.dismissed.insert(pair);
        }
        Ok(())
    }

    /// Close every active `alert_key` alert about an entity outside `current`:
    /// a renamed or deleted one leaves its alert with nothing to refresh it.
    pub async fn resolve_orphans(
        &mut self,
        conn: &mut Conn,
        alert_key: &str,
        current: &HashSet<String>,
    ) -> CoreResult<()> {
        self.check(alert_key)?;
        let orphans: Vec<String> = self
            .active
            .keys()
            .filter(|(key, entity)| key == alert_key && !current.contains(entity))
            .map(|(_, entity)| entity.clone())
            .collect();
        for entity in orphans {
            self.resolve_by_key(conn, alert_key, &entity).await?;
        }
        Ok(())
    }

    pub fn was_ever_dismissed(&self, alert_key: &str, entity_ref: &str) -> CoreResult<bool> {
        self.check(alert_key)?;
        Ok(self
            .dismissed
            .contains(&(alert_key.to_string(), entity_ref.to_string())))
    }

    pub async fn raise_alert(
        &mut self,
        conn: &mut Conn,
        domain: &str,
        severity: &str,
        message: &str,
        alert_key: &str,
        entity_ref: &str,
    ) -> CoreResult<DbRow> {
        self.check(alert_key)?;
        let pair = (alert_key.to_string(), entity_ref.to_string());
        if let Some(existing) = self.active.get_mut(&pair) {
            let sev_changed = existing.str("severity").as_deref() != Some(severity);
            let msg_changed = existing.str("message").as_deref() != Some(message);
            if sev_changed || msg_changed {
                let id = required_id(existing)?;
                conn.execute(
                    "UPDATE system_alerts SET severity = ?, message = ? WHERE id = ?",
                    crate::params![severity, message, id],
                )
                .await?;
                existing.insert("severity".to_string(), Value::String(severity.to_string()));
                existing.insert("message".to_string(), Value::String(message.to_string()));
            }
            return Ok(existing.clone());
        }
        let row = raise_alert(
            conn, domain, severity, message, alert_key, entity_ref, false,
        )
        .await?;
        self.active.insert(pair, row.clone());
        Ok(row)
    }

    pub async fn resolve_by_key(
        &mut self,
        conn: &mut Conn,
        alert_key: &str,
        entity_ref: &str,
    ) -> CoreResult<Option<DbRow>> {
        self.check(alert_key)?;
        let pair = (alert_key.to_string(), entity_ref.to_string());
        let Some(mut row) = self.active.remove(&pair) else {
            return Ok(None);
        };
        let id = required_id(&row)?;
        let now = db_now();
        conn.execute(
            "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
            crate::params![now, id],
        )
        .await?;
        Self::set_resolved_at(&mut row, now);
        self.dismissed.insert(pair);
        Ok(Some(row))
    }
}
