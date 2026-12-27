//! Hevy workouts service (module 5).
//!
//! Ported from `vitals/services/hevy_service.py`. Owns the workouts domain:
//!
//! * **Sync** — read Hevy's workout events since the last good pass, keep each
//!   full payload in `raw_payloads`, and normalise the exercise→set tree into
//!   `hevy_workouts` / `hevy_exercises` / `hevy_sets`. Re-sync is idempotent:
//!   a workout whose Hevy `updated_at` is unchanged is skipped; a changed one is
//!   re-normalised in place (children rebuilt); one deleted in Hevy is removed.
//! * **Progression** — per exercise, reduce the session history to the engine's
//!   `SessionResult` shape and ask `vitals_core::progression` what to do next.
//! * **Working-weight history** — per-exercise series for the dashboard charts.
//!
//! The DB functions take `&mut Conn`; the caller owns the transaction. Network
//! access goes through [`HevyEventSource`] so tests can inject a fake client.

use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use vitals_core::config::CoreConfig;
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::Source;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::progression::{
    evaluate_progression, ProgressionConfig, ProgressionVerdict, SessionResult,
};
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{db_now, format_datetime, now_local, now_utc, to_local_naive};
use vitals_integrations::hevy::{HevyClient, HevyError};
use vitals_runtime::RedisHandle;

/// Domain stored on every workout row and raw payload.
pub const DOMAIN: &str = "workouts";

/// Only these set types are "working sets" that drive progression / top weight.
pub const WORKING_SET_TYPES: &[&str] = &["normal", "failure"];

/// Where the next pass starts reading Hevy's event feed.
pub const SYNC_SINCE_KEY: &str = "hevy_events_since";
pub const EPOCH: &str = "1970-01-01T00:00:00Z";
pub const SYNC_SUCCESS_KEY: &str = "sync:last_success:hevy";

/// Each pass re-reads a day behind the last good one to absorb clock skew.
const SINCE_OVERLAP_DAYS: i64 = 1;

// ── Models ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HevySet {
    pub id: i64,
    pub exercise_id: i64,
    pub set_index: i64,
    pub set_type: String,
    pub weight_kg: Option<f64>,
    pub reps: Option<i64>,
    pub rpe: Option<f64>,
    pub distance_m: Option<f64>,
    pub duration_seconds: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HevyExercise {
    pub id: i64,
    pub workout_id: i64,
    pub exercise_index: i64,
    pub title: String,
    pub exercise_template_id: Option<String>,
    pub notes: Option<String>,
    pub superset_id: Option<i64>,
    pub sets: Vec<HevySet>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HevyWorkout {
    pub id: i64,
    pub external_id: String,
    pub raw_payload_id: Option<i64>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub start_time: Option<DateTime>,
    pub end_time: Option<DateTime>,
    pub duration_seconds: Option<i64>,
    pub hevy_updated_at: Option<DateTime>,
    pub program: Option<String>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub exercises: Vec<HevyExercise>,
}

/// One session of an exercise: date, working sets, technique notes.
pub type ExerciseSession = (Date, Vec<HevySet>, Option<String>);
pub type ExerciseSessions = Vec<ExerciseSession>;

// ── Client abstraction ───────────────────────────────────────────────────────

/// Minimal Hevy event-feed client used by [`sync`]. Implemented for the real
/// [`HevyClient`] and easy to fake in tests.
#[async_trait]
pub trait HevyEventSource: Send + Sync {
    fn is_configured(&self) -> bool;
    async fn fetch_workout_events(&self, since: &str) -> Result<Vec<Value>, HevyError>;
}

#[async_trait]
impl HevyEventSource for HevyClient {
    fn is_configured(&self) -> bool {
        HevyClient::is_configured(self)
    }

    async fn fetch_workout_events(&self, since: &str) -> Result<Vec<Value>, HevyError> {
        HevyClient::fetch_workout_events(self, since).await
    }
}

// ── Parsing helpers ──────────────────────────────────────────────────────────

fn replace_z(text: &str) -> String {
    text.replace('Z', "+00:00")
}

/// Parse an ISO-8601-ish timestamp into an aware UTC instant. Naive input is
/// assumed UTC, matching Python's `to_local_naive` convention.
fn parse_iso_utc(text: &str) -> Option<Timestamp> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(ts) = text.parse::<Timestamp>() {
        return Some(ts);
    }
    let normalized = replace_z(text);
    if let Ok(ts) = normalized.parse::<Timestamp>() {
        return Some(ts);
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
    ] {
        if let Ok(ts) = Timestamp::strptime(fmt, &normalized) {
            return Some(ts);
        }
    }
    if let Ok(dt) = normalized.parse::<DateTime>() {
        return TimeZone::UTC.to_timestamp(dt).ok();
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = DateTime::strptime(fmt, &normalized) {
            return TimeZone::UTC.to_timestamp(dt).ok();
        }
    }
    if let Ok(day) = Date::strptime("%Y-%m-%d", &normalized) {
        return TimeZone::UTC.to_timestamp(day.at(0, 0, 0, 0)).ok();
    }
    None
}

/// Parse a Hevy ISO-8601 timestamp into a naive **local** datetime.
pub fn parse_dt(value: &Value) -> Option<DateTime> {
    let text = match value {
        Value::String(text) if !text.is_empty() => text,
        _ => return None,
    };
    let utc = parse_iso_utc(text)?;
    to_local_naive(Some(utc))
}

/// Event feed timestamp; invalid/missing values sort at the minimum instant.
pub fn event_ts(value: &Value) -> Timestamp {
    match value {
        Value::String(text) if !text.is_empty() => parse_iso_utc(text).unwrap_or(Timestamp::MIN),
        _ => Timestamp::MIN,
    }
}

pub fn int_or_none(value: &Value) -> Option<i64> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f.trunc() as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn float_or_none(value: &Value) -> Option<f64> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn int_from(value: Option<&Value>) -> Option<i64> {
    value.and_then(int_or_none)
}

fn float_from(value: Option<&Value>) -> Option<f64> {
    value.and_then(float_or_none)
}

fn option_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(b)) => Some(if *b { "True" } else { "False" }.to_string()),
        _ => None,
    }
}

fn truthy_string(value: Option<&Value>) -> Option<String> {
    option_string(value).filter(|text| !text.is_empty())
}

/// Best-effort training-program tag from the workout title.
pub fn map_program(raw_workout: &Value) -> Option<String> {
    let title = raw_workout
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    for (token, label) in [
        ("program a", "A"),
        ("program b", "B"),
        ("day a", "A"),
        ("day b", "B"),
    ] {
        if title.contains(token) {
            return Some(label.to_string());
        }
    }
    None
}

fn event_workout_id(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Number(number)) => {
            let as_f64 = number.as_f64().unwrap_or(0.0);
            if as_f64 == 0.0 {
                String::new()
            } else {
                number.to_string()
            }
        }
        Some(Value::Bool(true)) => "True".to_string(),
        _ => String::new(),
    }
}

/// Collapse the feed to one event per workout — the newest by its own timestamp,
/// in first-seen order. Returns `(kind, external_id, event)` triples plus the
/// number of events that named no workout.
pub fn latest_per_workout(events: &[Value]) -> (Vec<(String, String, Value)>, usize) {
    let mut order: Vec<String> = Vec::new();
    let mut held: HashMap<String, (Timestamp, String, Value)> = HashMap::new();
    let mut unusable = 0usize;

    for event in events {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let (external_id, ts) = if kind == "updated" {
            let workout = event.get("workout").cloned().unwrap_or_else(|| json!({}));
            let id = event_workout_id(workout.get("id"));
            let ts = event_ts(workout.get("updated_at").unwrap_or(&Value::Null));
            (id, ts)
        } else if kind == "deleted" {
            let id = event_workout_id(event.get("id"));
            let ts = event_ts(event.get("deleted_at").unwrap_or(&Value::Null));
            (id, ts)
        } else {
            (String::new(), Timestamp::MIN)
        };
        if external_id.is_empty() {
            unusable += 1;
            continue;
        }
        let replace = match held.get(&external_id) {
            None => true,
            Some((held_ts, _, _)) => ts >= *held_ts,
        };
        if replace {
            if !held.contains_key(&external_id) {
                order.push(external_id.clone());
            }
            held.insert(external_id, (ts, kind.to_string(), event.clone()));
        }
    }

    let latest = order
        .into_iter()
        .filter_map(|id| held.remove(&id).map(|(_, kind, event)| (kind, id, event)))
        .collect();
    (latest, unusable)
}

// ── DB row helpers ───────────────────────────────────────────────────────────

/// SQLite's dynamic binder drops sub-second precision from `SqlVal::DateTime`;
/// Hevy's `updated_at` idempotency check needs it, so fractional datetimes are
/// stored as text in the same shape `timeutils::parse_datetime` reads back.
fn sql_datetime(conn: &Conn, dt: DateTime) -> SqlVal {
    if !conn.is_postgres() && dt.subsec_nanosecond() != 0 {
        let micros = dt.subsec_nanosecond() / 1_000;
        SqlVal::Text(format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            micros
        ))
    } else {
        SqlVal::DateTime(dt)
    }
}

fn sql_datetime_opt(conn: &Conn, dt: Option<DateTime>) -> SqlVal {
    match dt {
        Some(dt) => sql_datetime(conn, dt),
        None => SqlVal::NullDateTime,
    }
}

fn workout_from_row(row: &DbRow) -> CoreResult<HevyWorkout> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Internal("hevy_workouts row missing id".to_string()))?;
    let date = row
        .date("date")
        .ok_or_else(|| CoreError::Internal(format!("hevy_workouts row {id} missing date")))?;
    Ok(HevyWorkout {
        id,
        external_id: row.opt_str("external_id").unwrap_or_default(),
        raw_payload_id: row.opt_int("raw_payload_id"),
        title: row.opt_str("title"),
        description: row.opt_str("description"),
        start_time: row.opt_datetime("start_time"),
        end_time: row.opt_datetime("end_time"),
        duration_seconds: row.opt_int("duration_seconds"),
        hevy_updated_at: row.opt_datetime("hevy_updated_at"),
        program: row.opt_str("program"),
        date,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row
            .str("source")
            .unwrap_or_else(|| Source::HevyApi.as_str().to_string()),
        exercises: Vec::new(),
    })
}

fn exercise_from_row(row: &DbRow) -> CoreResult<HevyExercise> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Db("hevy_exercises row missing id".to_string()))?;
    let workout_id = row
        .int("workout_id")
        .ok_or_else(|| CoreError::Db(format!("hevy_exercises row {id} missing workout_id")))?;
    Ok(HevyExercise {
        id,
        workout_id,
        exercise_index: row.int("exercise_index").unwrap_or(0),
        title: row.opt_str("title").unwrap_or_else(|| "—".to_string()),
        exercise_template_id: row.opt_str("exercise_template_id"),
        notes: row.opt_str("notes"),
        superset_id: row.opt_int("superset_id"),
        sets: Vec::new(),
    })
}

fn set_from_row(row: &DbRow) -> CoreResult<HevySet> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Db("hevy_sets row missing id".to_string()))?;
    let exercise_id = row
        .int("exercise_id")
        .ok_or_else(|| CoreError::Db(format!("hevy_sets row {id} missing exercise_id")))?;
    Ok(HevySet {
        id,
        exercise_id,
        set_index: row.int("set_index").unwrap_or(0),
        set_type: row
            .opt_str("set_type")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "normal".to_string()),
        weight_kg: row.opt_float("weight_kg"),
        reps: row.opt_int("reps"),
        rpe: row.opt_float("rpe"),
        distance_m: row.opt_float("distance_m"),
        duration_seconds: row.opt_int("duration_seconds"),
    })
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

async fn load_children(conn: &mut Conn, workouts: &mut [HevyWorkout]) -> CoreResult<()> {
    if workouts.is_empty() {
        return Ok(());
    }
    let workout_ids: Vec<i64> = workouts.iter().map(|w| w.id).collect();
    let params: Vec<SqlVal> = workout_ids.iter().map(|id| SqlVal::Int(*id)).collect();
    let sql = format!(
        "SELECT * FROM hevy_exercises WHERE workout_id IN ({}) \
         ORDER BY workout_id, exercise_index, id",
        placeholders(workout_ids.len())
    );
    let exercise_rows = conn.query_all(&sql, params).await?;

    let exercise_ids: Vec<i64> = exercise_rows
        .iter()
        .filter_map(|row| row.int("id"))
        .collect();
    let mut sets_by_exercise: HashMap<i64, Vec<HevySet>> = HashMap::new();
    if !exercise_ids.is_empty() {
        let params: Vec<SqlVal> = exercise_ids.iter().map(|id| SqlVal::Int(*id)).collect();
        let sql = format!(
            "SELECT * FROM hevy_sets WHERE exercise_id IN ({}) \
             ORDER BY exercise_id, set_index, id",
            placeholders(exercise_ids.len())
        );
        for row in conn.query_all(&sql, params).await? {
            let set = set_from_row(&row)?;
            sets_by_exercise
                .entry(set.exercise_id)
                .or_default()
                .push(set);
        }
    }

    let mut exercises_by_workout: HashMap<i64, Vec<HevyExercise>> = HashMap::new();
    for row in exercise_rows {
        let mut exercise = exercise_from_row(&row)?;
        exercise.sets = sets_by_exercise.remove(&exercise.id).unwrap_or_default();
        exercises_by_workout
            .entry(exercise.workout_id)
            .or_default()
            .push(exercise);
    }
    for workout in workouts {
        workout.exercises = exercises_by_workout.remove(&workout.id).unwrap_or_default();
    }
    Ok(())
}

async fn get_workout_row_by_external(
    conn: &mut Conn,
    external_id: &str,
) -> CoreResult<Option<DbRow>> {
    conn.query_one(
        "SELECT * FROM hevy_workouts WHERE external_id = ?",
        vitals_core::params![external_id],
    )
    .await
}

// ── Sync ─────────────────────────────────────────────────────────────────────

async fn get_app_setting(conn: &mut Conn, key: &str) -> CoreResult<Option<Value>> {
    let row = conn
        .query_one(
            "SELECT * FROM app_settings WHERE key = ?",
            vitals_core::params![key],
        )
        .await?;
    Ok(row.and_then(|r| r.json("value")))
}

async fn set_app_setting(conn: &mut Conn, key: &str, value: Value) -> CoreResult<()> {
    let now = db_now();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        vec![
            key.into(),
            SqlVal::Json(value),
            SqlVal::DateTime(now),
            SqlVal::DateTime(now),
        ],
    )
    .await?;
    Ok(())
}

pub async fn stored_since(conn: &mut Conn) -> CoreResult<Option<String>> {
    match get_app_setting(conn, SYNC_SINCE_KEY).await? {
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text)),
        _ => Ok(None),
    }
}

pub async fn store_since(conn: &mut Conn, since: &str) -> CoreResult<()> {
    set_app_setting(conn, SYNC_SINCE_KEY, Value::String(since.to_string())).await
}

/// Watermark + timing captured before the network fetch. The fetch runs with
/// no connection/transaction open, then [`apply_fetched`] writes the events.
#[derive(Debug, Clone)]
pub struct HevySyncWatermark {
    pub since: String,
    pub full: bool,
    pub started: Timestamp,
}

/// Read the persisted watermark (or use the epoch when `force`). No network.
pub async fn prepare_sync(conn: &mut Conn, force: bool) -> CoreResult<HevySyncWatermark> {
    let stored = if force {
        None
    } else {
        stored_since(conn).await?
    };
    Ok(HevySyncWatermark {
        full: stored.is_none(),
        since: stored.unwrap_or_else(|| EPOCH.to_string()),
        started: now_utc(),
    })
}

/// Network phase: fetch every event since the watermark, without a DB handle.
pub async fn fetch_sync_events(
    client: &dyn HevyEventSource,
    watermark: &HevySyncWatermark,
) -> CoreResult<Vec<Value>> {
    client
        .fetch_workout_events(&watermark.since)
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))
}

/// Database phase: apply fetched events atomically (caller owns the tx).
pub async fn apply_fetched(
    conn: &mut Conn,
    events: &[Value],
    watermark: &HevySyncWatermark,
    force: bool,
) -> CoreResult<Value> {
    apply_events(conn, events, force, watermark.full, watermark.started).await
}

/// Sync via a client. Does not commit — the caller owns the transaction.
///
/// Convenience wrapper around `prepare_sync` + `fetch_sync_events` +
/// `apply_fetched`; callers that own a transaction should run the fetch phase
/// before acquiring the connection.
pub async fn sync(conn: &mut Conn, client: &dyn HevyEventSource, force: bool) -> CoreResult<Value> {
    let watermark = prepare_sync(conn, force).await?;
    let events = fetch_sync_events(client, &watermark).await?;
    apply_fetched(conn, &events, &watermark, force).await
}

/// Apply already-fetched raw events (useful for tests / replay). Reads the
/// persisted watermark unless `force`, then behaves exactly like [`sync`].
pub async fn sync_events(conn: &mut Conn, events: &[Value], force: bool) -> CoreResult<Value> {
    let stored = if force {
        None
    } else {
        stored_since(conn).await?
    };
    let full = stored.is_none();
    let started = now_utc();
    apply_events(conn, events, force, full, started).await
}

async fn existing_updated_by_external(
    conn: &mut Conn,
    external_ids: &[String],
) -> CoreResult<HashMap<String, Option<DateTime>>> {
    const CHUNK: usize = 500;
    let mut out = HashMap::new();
    for chunk in external_ids.chunks(CHUNK) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT external_id, hevy_updated_at FROM hevy_workouts WHERE external_id IN ({})",
            placeholders(chunk.len())
        );
        let params: Vec<SqlVal> = chunk.iter().map(|id| SqlVal::from(id.as_str())).collect();
        for row in conn.query_all(&sql, params).await? {
            if let Some(ext_id) = row.opt_str("external_id") {
                out.insert(ext_id, row.opt_datetime("hevy_updated_at"));
            }
        }
    }
    Ok(out)
}

/// Apply the collapsed event feed. Public for raw-JSON replay.
pub async fn apply_events(
    conn: &mut Conn,
    events: &[Value],
    force: bool,
    full: bool,
    started: Timestamp,
) -> CoreResult<Value> {
    let (latest, unusable) = latest_per_workout(events);
    let updated_ids: Vec<String> = latest
        .iter()
        .filter(|(kind, _, _)| kind != "deleted")
        .map(|(_, ext_id, _)| ext_id.clone())
        .collect();
    let existing_updated_map = if force {
        HashMap::new()
    } else {
        existing_updated_by_external(conn, &updated_ids).await?
    };

    let fetched = events.len() as i64;
    let mut created = 0i64;
    let mut updated = 0i64;
    let mut deleted = 0i64;
    let mut skipped = unusable as i64;

    for (kind, external_id, event) in latest {
        if kind == "deleted" {
            if delete_workout(conn, &external_id).await? {
                deleted += 1;
            } else {
                skipped += 1;
            }
            continue;
        }

        let raw = event
            .get("workout")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let hevy_updated = raw.get("updated_at").and_then(parse_dt);
        if !force {
            if let Some(existing_updated) = existing_updated_map.get(&external_id) {
                if *existing_updated == hevy_updated {
                    skipped += 1;
                    continue;
                }
            }
        }

        let raw_row = raw_payload_service::upsert_raw_payload(
            conn,
            DOMAIN,
            Source::HevyApi.as_str(),
            &external_id,
            raw.clone(),
        )
        .await?;
        let raw_payload_id = raw_row
            .int("id")
            .ok_or_else(|| CoreError::Internal("raw_payload missing id".to_string()))?;
        let was_created = upsert_workout(conn, &raw, raw_payload_id).await?;
        raw_payload_service::mark_processed(conn, raw_payload_id).await?;
        if was_created {
            created += 1;
        } else {
            updated += 1;
        }
    }

    // Only now, with every event applied: an exception above leaves the old mark.
    let mark = (started - SignedDuration::from_hours(SINCE_OVERLAP_DAYS * 24))
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    store_since(conn, &mark).await?;

    let total = workout_count(conn, None).await?;
    Ok(json!({
        "fetched": fetched,
        "created": created,
        "updated": updated,
        "deleted": deleted,
        "skipped": skipped,
        "full": full,
        "total": total,
    }))
}

/// Remove a workout Hevy no longer has, children first. The raw payload is kept
/// but stamped processed so the nightly sweep cannot resurrect it.
pub async fn delete_workout(conn: &mut Conn, external_id: &str) -> CoreResult<bool> {
    if let Some(raw_row) =
        raw_payload_service::find_raw_payload(conn, DOMAIN, Source::HevyApi.as_str(), external_id)
            .await?
    {
        if raw_row
            .v("processed_at")
            .map(Value::is_null)
            .unwrap_or(true)
        {
            if let Some(raw_id) = raw_row.int("id") {
                raw_payload_service::mark_processed(conn, raw_id).await?;
            }
        }
    }

    let Some(workout) = get_workout_row_by_external(conn, external_id).await? else {
        return Ok(false);
    };
    let workout_id = workout
        .int("id")
        .ok_or_else(|| CoreError::Internal("hevy_workouts row missing id".to_string()))?;
    conn.execute(
        "DELETE FROM hevy_sets WHERE exercise_id IN \
         (SELECT id FROM hevy_exercises WHERE workout_id = ?)",
        vitals_core::params![workout_id],
    )
    .await?;
    conn.execute(
        "DELETE FROM hevy_exercises WHERE workout_id = ?",
        vitals_core::params![workout_id],
    )
    .await?;
    conn.execute(
        "DELETE FROM hevy_workouts WHERE id = ?",
        vitals_core::params![workout_id],
    )
    .await?;
    Ok(true)
}

fn parse_external_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(Value::Number(number)) => {
            let f = number.as_f64()?;
            if f.is_finite() {
                Some(number.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Create or refresh a workout + its exercise/set children. Returns `true` when
/// a new workout row was created (false = updated in place).
pub async fn upsert_workout(conn: &mut Conn, raw: &Value, raw_payload_id: i64) -> CoreResult<bool> {
    let external_id = parse_external_id(raw.get("id"))
        .ok_or_else(|| CoreError::Validation("hevy workout id is required".to_string()))?;
    let start = raw.get("start_time").and_then(parse_dt);
    let end = raw.get("end_time").and_then(parse_dt);
    let duration = match (start, end) {
        (Some(start), Some(end)) => Some(start.duration_until(end).as_secs()),
        _ => None,
    };
    let on_date = start
        .or(end)
        .map(|dt| dt.date())
        .unwrap_or_else(|| now_local().date());
    let title = option_string(raw.get("title"));
    let description = option_string(raw.get("description"));
    let hevy_updated = raw.get("updated_at").and_then(parse_dt);
    let program = map_program(raw);

    let existing = get_workout_row_by_external(conn, &external_id).await?;
    let created = existing.is_none();
    let now = db_now();

    let start_val = sql_datetime_opt(conn, start);
    let end_val = sql_datetime_opt(conn, end);
    let updated_val = sql_datetime_opt(conn, hevy_updated);

    let workout_id = if let Some(existing) = &existing {
        let workout_id = existing
            .int("id")
            .ok_or_else(|| CoreError::Internal("hevy_workouts row missing id".to_string()))?;
        let params = vec![
            SqlVal::Int(raw_payload_id),
            SqlVal::text_opt(title.clone()),
            SqlVal::text_opt(description.clone()),
            start_val,
            end_val,
            SqlVal::int_opt(duration),
            updated_val,
            SqlVal::text_opt(program.clone()),
            on_date.into(),
            Source::HevyApi.as_str().into(),
            SqlVal::DateTime(now),
            SqlVal::Int(workout_id),
        ];
        conn.execute(
            "UPDATE hevy_workouts SET raw_payload_id = ?, title = ?, description = ?, \
             start_time = ?, end_time = ?, duration_seconds = ?, hevy_updated_at = ?, program = ?, \
             date = ?, source = ?, updated_at = ? WHERE id = ?",
            params,
        )
        .await?;
        workout_id
    } else {
        let params = vec![
            external_id.as_str().into(),
            SqlVal::Int(raw_payload_id),
            SqlVal::text_opt(title),
            SqlVal::text_opt(description),
            start_val,
            end_val,
            SqlVal::int_opt(duration),
            updated_val,
            SqlVal::text_opt(program),
            on_date.into(),
            DOMAIN.into(),
            Source::HevyApi.as_str().into(),
            SqlVal::DateTime(now),
            SqlVal::DateTime(now),
        ];
        conn.insert(
            "INSERT INTO hevy_workouts \
             (external_id, raw_payload_id, title, description, start_time, end_time, \
              duration_seconds, hevy_updated_at, program, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params,
        )
        .await?
    };

    // Rebuild children so a changed workout never leaves orphaned rows. Delete
    // sets then exercises explicitly (SQLite does not enforce FK cascade).
    if !created {
        conn.execute(
            "DELETE FROM hevy_sets WHERE exercise_id IN \
             (SELECT id FROM hevy_exercises WHERE workout_id = ?)",
            vitals_core::params![workout_id],
        )
        .await?;
        conn.execute(
            "DELETE FROM hevy_exercises WHERE workout_id = ?",
            vitals_core::params![workout_id],
        )
        .await?;
    }

    if let Some(exercises) = raw.get("exercises").and_then(Value::as_array) {
        for ex_raw in exercises {
            if !ex_raw.is_object() {
                continue;
            }
            let exercise_index = int_from(ex_raw.get("index")).unwrap_or(0);
            let exercise_title =
                truthy_string(ex_raw.get("title")).unwrap_or_else(|| "—".to_string());
            let exercise_id = conn
                .insert(
                    "INSERT INTO hevy_exercises \
                     (workout_id, exercise_index, title, exercise_template_id, notes, superset_id, \
                      created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                    vec![
                        SqlVal::Int(workout_id),
                        SqlVal::Int(exercise_index),
                        exercise_title.into(),
                        SqlVal::text_opt(option_string(ex_raw.get("exercise_template_id"))),
                        SqlVal::text_opt(option_string(ex_raw.get("notes"))),
                        SqlVal::int_opt(int_from(ex_raw.get("superset_id"))),
                        SqlVal::DateTime(now),
                        SqlVal::DateTime(now),
                    ],
                )
                .await?;

            if let Some(sets) = ex_raw.get("sets").and_then(Value::as_array) {
                let valid_sets: Vec<&Value> = sets.iter().filter(|s| s.is_object()).collect();
                const SET_BATCH: usize = 50;
                for chunk in valid_sets.chunks(SET_BATCH) {
                    let row_ph = "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
                    let tuples = vec![row_ph; chunk.len()].join(", ");
                    let sql = format!(
                        "INSERT INTO hevy_sets \
                         (exercise_id, set_index, set_type, weight_kg, reps, rpe, distance_m, \
                          duration_seconds, created_at, updated_at) \
                         VALUES {tuples}"
                    );
                    let mut params: Vec<SqlVal> = Vec::with_capacity(chunk.len() * 10);
                    for set_raw in chunk {
                        let set_index = int_from(set_raw.get("index")).unwrap_or(0);
                        let set_type = truthy_string(set_raw.get("type"))
                            .unwrap_or_else(|| "normal".to_string());
                        params.push(SqlVal::Int(exercise_id));
                        params.push(SqlVal::Int(set_index));
                        params.push(set_type.into());
                        params.push(SqlVal::float_opt(float_from(set_raw.get("weight_kg"))));
                        params.push(SqlVal::int_opt(int_from(set_raw.get("reps"))));
                        params.push(SqlVal::float_opt(float_from(set_raw.get("rpe"))));
                        params.push(SqlVal::float_opt(float_from(
                            set_raw.get("distance_meters"),
                        )));
                        params.push(SqlVal::int_opt(int_from(set_raw.get("duration_seconds"))));
                        params.push(SqlVal::DateTime(now));
                        params.push(SqlVal::DateTime(now));
                    }
                    conn.execute(&sql, params).await?;
                }
            }
        }
    }
    Ok(created)
}

pub async fn reparse_from_raw(conn: &mut Conn, raw_row: &DbRow) -> CoreResult<()> {
    let payload = raw_row.json("payload").unwrap_or(Value::Null);
    let raw = if payload.is_object() {
        payload
    } else {
        json!({})
    };
    let raw_payload_id = raw_row
        .int("id")
        .ok_or_else(|| CoreError::Internal("raw_payload missing id".to_string()))?;
    upsert_workout(conn, &raw, raw_payload_id).await?;
    Ok(())
}

struct HevyReparse;

#[async_trait]
impl raw_payload_service::ReparseCallback for HevyReparse {
    async fn reparse(&mut self, conn: &mut Conn, raw: DbRow) -> CoreResult<()> {
        reparse_from_raw(conn, &raw).await
    }
}

/// Sweep Hevy raw payloads still pending a normalized workout row.
pub async fn reparse_pending(conn: &mut Conn, limit: i64, since_days: i64) -> CoreResult<usize> {
    let mut callback = HevyReparse;
    raw_payload_service::sweep_domain_opts(
        conn,
        DOMAIN,
        "EXISTS (SELECT 1 FROM hevy_workouts WHERE hevy_workouts.raw_payload_id = raw_payloads.id)",
        &mut callback,
        limit,
        since_days,
    )
    .await
}

pub async fn reparse_pending_default(conn: &mut Conn) -> CoreResult<usize> {
    reparse_pending(
        conn,
        raw_payload_service::REPARSE_BATCH,
        raw_payload_service::REPARSE_WINDOW_DAYS,
    )
    .await
}

// ── Reads ────────────────────────────────────────────────────────────────────

fn round0(value: f64) -> i64 {
    value.round_ties_even() as i64
}

fn round1(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    (value * 10.0).round_ties_even() / 10.0
}

pub async fn get_workout_by_external(
    conn: &mut Conn,
    external_id: &str,
) -> CoreResult<Option<HevyWorkout>> {
    let Some(row) = get_workout_row_by_external(conn, external_id).await? else {
        return Ok(None);
    };
    let mut workouts = vec![workout_from_row(&row)?];
    load_children(conn, &mut workouts).await?;
    Ok(workouts.pop())
}

/// Alias for [`get_workout_by_external`].
pub async fn get_workout(conn: &mut Conn, external_id: &str) -> CoreResult<Option<HevyWorkout>> {
    get_workout_by_external(conn, external_id).await
}

pub async fn get_workout_by_id(
    conn: &mut Conn,
    workout_id: i64,
) -> CoreResult<Option<HevyWorkout>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM hevy_workouts WHERE id = ?",
            vitals_core::params![workout_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let mut workouts = vec![workout_from_row(&row)?];
    load_children(conn, &mut workouts).await?;
    Ok(workouts.pop())
}

pub async fn list_workouts(conn: &mut Conn, limit: i64) -> CoreResult<Vec<HevyWorkout>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hevy_workouts ORDER BY date DESC, start_time DESC LIMIT ?",
            vitals_core::params![limit],
        )
        .await?;
    let mut workouts: Vec<HevyWorkout> = rows
        .iter()
        .map(workout_from_row)
        .collect::<CoreResult<Vec<_>>>()?;
    load_children(conn, &mut workouts).await?;
    Ok(workouts)
}

pub async fn list_workouts_default(conn: &mut Conn) -> CoreResult<Vec<HevyWorkout>> {
    list_workouts(conn, 50).await
}

/// One session the way a reader needs it: when, what, how much work.
pub fn workout_summary(workout: &HevyWorkout) -> Value {
    let mut volume = 0.0f64;
    let mut working_sets = 0i64;
    let mut exercise_details: Vec<Value> = Vec::new();

    for exercise in &workout.exercises {
        let mut exercise_volume = 0.0f64;
        let mut exercise_sets = 0i64;
        let mut weights: Vec<f64> = Vec::new();
        let mut reps: Vec<i64> = Vec::new();
        let mut rpes: Vec<f64> = Vec::new();

        for set in &exercise.sets {
            if !WORKING_SET_TYPES.contains(&set.set_type.as_str()) {
                continue;
            }
            working_sets += 1;
            exercise_sets += 1;
            if let (Some(weight), Some(rep)) = (set.weight_kg, set.reps) {
                if weight != 0.0 && rep != 0 {
                    let set_volume = weight * rep as f64;
                    volume += set_volume;
                    exercise_volume += set_volume;
                }
            }
            if let Some(weight) = set.weight_kg {
                weights.push(weight);
            }
            if let Some(rep) = set.reps {
                reps.push(rep);
            }
            if let Some(rpe) = set.rpe {
                rpes.push(rpe);
            }
        }

        let top_weight = weights
            .iter()
            .copied()
            .reduce(|a, b| if b > a { b } else { a });
        let mean_rpe = if rpes.is_empty() {
            None
        } else {
            Some(round1(rpes.iter().sum::<f64>() / rpes.len() as f64))
        };
        let rounded_volume = round0(exercise_volume);
        exercise_details.push(json!({
            "title": exercise.title,
            "working_sets": exercise_sets,
            "volume_kg": if rounded_volume != 0 { json!(rounded_volume) } else { Value::Null },
            "top_weight_kg": top_weight,
            "total_reps": if reps.is_empty() { Value::Null } else { json!(reps.iter().sum::<i64>()) },
            "mean_rpe": mean_rpe,
        }));
    }

    let rounded_volume = round0(volume);
    let duration_min = workout
        .duration_seconds
        .filter(|seconds| *seconds != 0)
        .map(|seconds| round0(seconds as f64 / 60.0));
    json!({
        "date": workout.date.to_string(),
        "title": workout.title,
        "program": workout.program,
        "start_time": workout.start_time.map(format_datetime),
        "duration_min": duration_min,
        "working_sets": working_sets,
        "volume_kg": if rounded_volume != 0 { json!(rounded_volume) } else { Value::Null },
        "exercises": workout.exercises.iter().map(|e| e.title.clone()).collect::<Vec<_>>(),
        "exercise_details": exercise_details,
    })
}

async fn workout_count_rows(conn: &mut Conn, since: Option<Date>) -> CoreResult<i64> {
    let row = match since {
        Some(since) => {
            conn.query_one(
                "SELECT COUNT(*) AS v FROM hevy_workouts WHERE date >= ?",
                vitals_core::params![since],
            )
            .await?
        }
        None => {
            conn.query_one("SELECT COUNT(*) AS v FROM hevy_workouts", vec![])
                .await?
        }
    };
    Ok(row.and_then(|r| r.int("v")).unwrap_or(0))
}

pub async fn workout_count(conn: &mut Conn, since: Option<Date>) -> CoreResult<i64> {
    workout_count_rows(conn, since).await
}

/// Convenience for the common "all workouts" call.
pub async fn workout_count_all(conn: &mut Conn) -> CoreResult<i64> {
    workout_count(conn, None).await
}

pub async fn latest_workout_date(conn: &mut Conn) -> CoreResult<Option<Date>> {
    let row = conn
        .query_one("SELECT MAX(date) AS d FROM hevy_workouts", vec![])
        .await?;
    Ok(row.and_then(|r| r.date("d")))
}

pub async fn exercise_count(conn: &mut Conn) -> CoreResult<i64> {
    let row = conn
        .query_one(
            "SELECT COUNT(DISTINCT exercise_template_id) AS v FROM hevy_exercises \
             WHERE exercise_template_id IS NOT NULL",
            vec![],
        )
        .await?;
    Ok(row.and_then(|r| r.int("v")).unwrap_or(0))
}

pub async fn exercise_catalog(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let rows = conn
        .query_all(
            "SELECT e.exercise_template_id AS exercise_template_id, e.title AS title, \
             e.workout_id AS workout_id, w.date AS workout_date, \
             w.start_time AS workout_start_time, w.id AS wid, e.id AS eid \
             FROM hevy_exercises e JOIN hevy_workouts w ON e.workout_id = w.id \
             WHERE e.exercise_template_id IS NOT NULL",
            vec![],
        )
        .await?;

    struct CatalogEntry {
        title: String,
        sessions: HashSet<i64>,
        last_date: Option<Date>,
        latest_key: (Option<Date>, Option<DateTime>, i64, i64),
    }

    let mut by_template: HashMap<String, CatalogEntry> = HashMap::new();
    for row in &rows {
        let Some(tid) = row.opt_str("exercise_template_id") else {
            continue;
        };
        let title = row.opt_str("title").unwrap_or_default();
        let workout_id = row.int("workout_id").unwrap_or(0);
        let workout_date = row.date("workout_date");
        let workout_start = row.opt_datetime("workout_start_time");
        let wid = row.int("wid").unwrap_or(workout_id);
        let eid = row.int("eid").unwrap_or(0);
        let key = (workout_date, workout_start, wid, eid);

        match by_template.get_mut(&tid) {
            Some(entry) => {
                entry.sessions.insert(workout_id);
                if workout_date > entry.last_date {
                    entry.last_date = workout_date;
                }
                if key > entry.latest_key {
                    entry.latest_key = key;
                    entry.title = title;
                }
            }
            None => {
                let mut sessions = HashSet::new();
                sessions.insert(workout_id);
                by_template.insert(
                    tid,
                    CatalogEntry {
                        title,
                        sessions,
                        last_date: workout_date,
                        latest_key: key,
                    },
                );
            }
        }
    }

    let mut items: Vec<(String, CatalogEntry)> = by_template.into_iter().collect();
    items.sort_by(|(tid_a, a), (tid_b, b)| {
        b.last_date.cmp(&a.last_date).then_with(|| tid_a.cmp(tid_b))
    });

    Ok(items
        .into_iter()
        .map(|(tid, entry)| {
            json!({
                "exercise_template_id": tid,
                "title": entry.title,
                "sessions": entry.sessions.len() as i64,
                "last_date": entry.last_date.map(|d| d.to_string()),
            })
        })
        .collect())
}

/// Activity timing metadata used to match Garmin strength sessions to Hevy workouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityTiming {
    pub index: usize,
    pub activity_type: String,
    pub start_time: Option<DateTime>,
    pub duration_seconds: Option<i64>,
}

/// Strength activity types eligible to merge into a Hevy workout row.
pub fn is_strength_activity_type(activity_type: &str) -> bool {
    let normalized = activity_type.trim().to_ascii_lowercase();
    normalized == "strength_training" || normalized.contains("strength")
}

fn interval_seconds(
    start_time: Option<DateTime>,
    end_time: Option<DateTime>,
    duration_seconds: Option<i64>,
) -> Option<(i64, i64)> {
    let start = TimeZone::UTC.to_timestamp(start_time?).ok()?.as_second();
    let end = if let Some(e) = end_time {
        let e_sec = TimeZone::UTC.to_timestamp(e).ok()?.as_second();
        if e_sec > start {
            e_sec
        } else if let Some(d) = duration_seconds.filter(|d| *d > 0) {
            start.saturating_add(d)
        } else {
            start
        }
    } else if let Some(d) = duration_seconds.filter(|d| *d > 0) {
        start.saturating_add(d)
    } else {
        start
    };
    Some((start, end))
}

fn overlap_score(w: (i64, i64), a: (i64, i64)) -> Option<(i64, i64)> {
    let (ws, we) = w;
    let (as_, ae) = a;
    let distance = -(ws - as_).abs();
    if we > ws && ae > as_ {
        let overlap = we.min(ae) - ws.max(as_);
        (overlap > 0).then_some((overlap, distance))
    } else if we == ws && ae > as_ {
        (as_ <= ws && ws <= ae).then_some((1, distance))
    } else if ae == as_ && we > ws {
        (ws <= as_ && as_ <= we).then_some((1, distance))
    } else {
        (ws == as_).then_some((1, 0))
    }
}

/// Match Hevy workouts to Garmin strength activities one-to-one by time overlap.
///
/// Returns a map from `workout_index` (in `workouts`) to `activity.index`.
/// Pairs are chosen greedily in descending order of overlap seconds, breaking
/// ties by smallest start-time delta.
pub fn match_workouts_with_activities(
    workouts: &[HevyWorkout],
    activities: &[ActivityTiming],
) -> HashMap<usize, usize> {
    let mut candidates: Vec<((i64, i64), usize, usize)> = Vec::new();
    for (wi, w) in workouts.iter().enumerate() {
        let Some(w_interval) = interval_seconds(w.start_time, w.end_time, w.duration_seconds)
        else {
            continue;
        };
        for a in activities {
            if !is_strength_activity_type(&a.activity_type) {
                continue;
            }
            let Some(a_interval) = interval_seconds(a.start_time, None, a.duration_seconds) else {
                continue;
            };
            if let Some(score) = overlap_score(w_interval, a_interval) {
                candidates.push((score, wi, a.index));
            }
        }
    }

    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut matched: HashMap<usize, usize> = HashMap::new();
    let mut used_activities: HashSet<usize> = HashSet::new();
    for (_, wi, ai) in candidates {
        if matched.contains_key(&wi) || used_activities.contains(&ai) {
            continue;
        }
        matched.insert(wi, ai);
        used_activities.insert(ai);
    }
    matched
}

pub async fn exercise_sessions_by_template(
    conn: &mut Conn,
    exercise_template_ids: Option<&[String]>,
) -> CoreResult<HashMap<String, ExerciseSessions>> {
    let mut out: HashMap<String, ExerciseSessions> = HashMap::new();
    if let Some(ids) = exercise_template_ids {
        if ids.is_empty() {
            return Ok(out);
        }
    }

    let (scope, params): (String, Vec<SqlVal>) = match exercise_template_ids {
        Some(ids) => (
            format!("e.exercise_template_id IN ({})", placeholders(ids.len())),
            ids.iter().map(|id| SqlVal::from(id.as_str())).collect(),
        ),
        None => ("e.exercise_template_id IS NOT NULL".to_string(), Vec::new()),
    };

    let exercise_sql = format!(
        "SELECT e.exercise_template_id AS tid, w.date AS date, e.id AS id, e.notes AS notes \
         FROM hevy_exercises e JOIN hevy_workouts w ON e.workout_id = w.id \
         WHERE {scope} ORDER BY w.date, e.id"
    );
    let exercise_rows = conn.query_all(&exercise_sql, params.clone()).await?;

    let sets_sql = format!(
        "SELECT s.* FROM hevy_sets s JOIN hevy_exercises e ON s.exercise_id = e.id \
         WHERE {scope} AND s.set_type IN ('normal', 'failure') \
         ORDER BY s.exercise_id, s.set_index, s.id"
    );
    let mut sets_by_exercise: HashMap<i64, Vec<HevySet>> = HashMap::new();
    for row in conn.query_all(&sets_sql, params).await? {
        let set = set_from_row(&row)?;
        sets_by_exercise
            .entry(set.exercise_id)
            .or_default()
            .push(set);
    }

    for row in exercise_rows {
        let Some(template_id) = row.opt_str("tid") else {
            continue;
        };
        let Some(on_date) = row.date("date") else {
            continue;
        };
        let Some(exercise_id) = row.int("id") else {
            continue;
        };
        let sets = sets_by_exercise.remove(&exercise_id).unwrap_or_default();
        if sets.is_empty() {
            continue;
        }
        out.entry(template_id)
            .or_default()
            .push((on_date, sets, row.opt_str("notes")));
    }
    Ok(out)
}

async fn exercise_sessions(
    conn: &mut Conn,
    exercise_template_id: &str,
) -> CoreResult<ExerciseSessions> {
    let ids = vec![exercise_template_id.to_string()];
    let mut by_template = exercise_sessions_by_template(conn, Some(&ids)).await?;
    Ok(by_template.remove(exercise_template_id).unwrap_or_default())
}

/// Reduce a session's working sets to the engine shape: the heaviest weight
/// used and the reps of every set at that weight.
pub fn top_weight_session(on_date: Date, sets: &[HevySet]) -> Option<SessionResult> {
    let weighted: Vec<&HevySet> = sets
        .iter()
        .filter(|s| s.weight_kg.is_some() && s.reps.is_some())
        .collect();
    if weighted.is_empty() {
        return None;
    }
    let top = weighted
        .iter()
        .filter_map(|s| s.weight_kg)
        .reduce(|a, b| if b > a { b } else { a })?;
    let reps: Vec<i32> = weighted
        .iter()
        .filter(|s| s.weight_kg == Some(top))
        .filter_map(|s| s.reps)
        .map(|r| r.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
        .collect();
    Some(SessionResult {
        on_date,
        weight_kg: top,
        reps,
    })
}

/// Top working weight per session over time — the working-weight chart.
pub fn series_from_sessions(sessions: &ExerciseSessions) -> Vec<Value> {
    let mut series = Vec::new();
    for (on_date, sets, _notes) in sessions {
        if let Some(session) = top_weight_session(*on_date, sets) {
            series.push(json!({
                "date": on_date.to_string(),
                "weight_kg": session.weight_kg,
                "top_reps": session.reps.iter().copied().max(),
                "sets": session.reps.len(),
            }));
        }
    }
    series
}

/// The progression verdict (🟢/🟡/🔴) for one exercise from its history.
pub fn progression_from_sessions(
    sessions: &ExerciseSessions,
    config: Option<&ProgressionConfig>,
) -> Option<ProgressionVerdict> {
    let results: Vec<SessionResult> = sessions
        .iter()
        .filter_map(|(on_date, sets, _notes)| top_weight_session(*on_date, sets))
        .collect();
    let default = ProgressionConfig::default();
    evaluate_progression(&results, config.unwrap_or(&default))
}

/// Most recent technique note recorded for an exercise (from Hevy).
pub fn notes_from_sessions(sessions: &ExerciseSessions) -> Option<String> {
    for (_date, _sets, notes) in sessions.iter().rev() {
        if let Some(note) = notes.as_deref().filter(|n| !n.is_empty()) {
            return Some(note.to_string());
        }
    }
    None
}

pub async fn working_weight_series(
    conn: &mut Conn,
    exercise_template_id: &str,
) -> CoreResult<Vec<Value>> {
    let sessions = exercise_sessions(conn, exercise_template_id).await?;
    Ok(series_from_sessions(&sessions))
}

pub async fn progression_for_exercise(
    conn: &mut Conn,
    exercise_template_id: &str,
    config: Option<&ProgressionConfig>,
) -> CoreResult<Option<ProgressionVerdict>> {
    let sessions = exercise_sessions(conn, exercise_template_id).await?;
    Ok(progression_from_sessions(&sessions, config))
}

pub async fn latest_notes(
    conn: &mut Conn,
    exercise_template_id: &str,
) -> CoreResult<Option<String>> {
    let sessions = exercise_sessions(conn, exercise_template_id).await?;
    Ok(notes_from_sessions(&sessions))
}

// ── Scheduler job ────────────────────────────────────────────────────────────

/// Sync using the configured client (`VITALS_HEVY_API_KEY`). Unconfigured
/// returns `Ok(None)`. Commits on success and records `sync:last_success:hevy`.
pub async fn sync_job(db: &Db, redis: Option<&RedisHandle>) -> CoreResult<Option<Value>> {
    let config = match CoreConfig::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::warn!(error = %err, "hevy sync: failed to reload config; using cached config");
            CoreConfig::load_cached().clone()
        }
    };
    let client = HevyClient::from_config(&config);
    sync_job_with_client(db, redis, &client).await
}

/// Same as [`sync_job`] with an injected client (tests / CLI).
pub async fn sync_job_with_client(
    db: &Db,
    redis: Option<&RedisHandle>,
    client: &dyn HevyEventSource,
) -> CoreResult<Option<Value>> {
    if !client.is_configured() {
        return Ok(None);
    }
    let watermark = {
        let mut conn = db.acquire().await?;
        prepare_sync(&mut conn, false).await?
    };
    let events = fetch_sync_events(client, &watermark).await?;
    let mut conn = db.acquire().await?;
    conn.begin().await?;
    let summary = match apply_fetched(&mut conn, &events, &watermark, false).await {
        Ok(summary) => summary,
        Err(error) => {
            let _ = conn.rollback().await;
            return Err(error);
        }
    };
    conn.commit().await?;
    if let Some(redis) = redis {
        let epoch = Timestamp::now().as_second();
        if !redis.set(SYNC_SUCCESS_KEY, &epoch.to_string()).await {
            tracing::warn!("hevy sync: failed to persist sync success timestamp in Redis");
        }
    }
    Ok(Some(summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(index: i64, weight: f64, reps: i64) -> HevySet {
        HevySet {
            set_index: index,
            set_type: "normal".to_string(),
            weight_kg: Some(weight),
            reps: Some(reps),
            ..HevySet::default()
        }
    }

    #[test]
    fn latest_event_per_workout_uses_its_own_timestamp() {
        let events = vec![
            json!({"type": "updated", "workout": {"id": "w1", "updated_at": "2026-06-10T11:00:00Z"}}),
            json!({"type": "deleted", "id": "w1", "deleted_at": "2026-06-10T09:00:00Z"}),
            json!({"type": "updated", "workout": {"id": "w2", "updated_at": "2026-06-11T11:00:00Z"}}),
            json!({"type": "unknown", "id": "w3"}),
            json!({"type": "updated", "workout": {}}),
        ];
        let (latest, unusable) = latest_per_workout(&events);
        assert_eq!(unusable, 2);
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].0, "updated");
        assert_eq!(latest[0].1, "w1");
        assert_eq!(latest[1].0, "updated");
        assert_eq!(latest[1].1, "w2");
    }

    #[test]
    fn latest_deleted_wins_when_it_is_newer() {
        let events = vec![
            json!({"type": "updated", "workout": {"id": "w1", "updated_at": "2026-06-11T11:00:00Z"}}),
            json!({"type": "deleted", "id": "w1", "deleted_at": "2026-06-12T09:00:00Z"}),
        ];
        let (latest, unusable) = latest_per_workout(&events);
        assert_eq!(unusable, 0);
        assert_eq!(latest[0].0, "deleted");
    }

    #[test]
    fn program_and_tolerant_numbers_match_python() {
        assert_eq!(
            map_program(&json!({"title": "Day A — Push"})),
            Some("A".to_string())
        );
        assert_eq!(
            map_program(&json!({"title": "PROGRAM B"})),
            Some("B".to_string())
        );
        assert_eq!(map_program(&json!({"title": "Push"})), None);
        assert_eq!(int_or_none(&json!("12")), Some(12));
        assert_eq!(int_or_none(&json!(12.9)), Some(12));
        assert_eq!(int_or_none(&json!(true)), Some(1));
        assert_eq!(int_or_none(&json!("nope")), None);
        assert_eq!(float_or_none(&json!("2.5")), Some(2.5));
        assert_eq!(float_or_none(&json!(null)), None);
    }

    #[test]
    fn series_uses_top_weight_and_working_sets() {
        let sessions: ExerciseSessions = vec![
            (
                jiff::civil::date(2026, 6, 1),
                vec![set(0, 80.0, 10), set(1, 80.0, 9)],
                None,
            ),
            (
                jiff::civil::date(2026, 6, 8),
                vec![set(0, 82.5, 8)],
                Some("elbows".to_string()),
            ),
        ];
        let series = series_from_sessions(&sessions);
        assert_eq!(series[0]["weight_kg"], 80.0);
        assert_eq!(series[1]["weight_kg"], 82.5);
        assert_eq!(series[0]["sets"], 2);
        assert_eq!(notes_from_sessions(&sessions), Some("elbows".to_string()));
    }

    #[test]
    fn progression_advances_at_the_top_of_the_range() {
        let sessions: ExerciseSessions = vec![(
            jiff::civil::date(2026, 6, 8),
            vec![set(0, 80.0, 12), set(1, 80.0, 12), set(2, 80.0, 12)],
            None,
        )];
        let config = ProgressionConfig {
            rep_min: 8,
            rep_max: 12,
            increment_kg: 2.5,
            ..ProgressionConfig::default()
        };
        let verdict = progression_from_sessions(&sessions, Some(&config)).unwrap();
        assert_eq!(verdict.status, "advance");
        assert_eq!(verdict.suggested_weight_kg, Some(82.5));
    }

    #[test]
    fn parse_external_id_rejects_null_bool_and_blank() {
        assert_eq!(parse_external_id(None), None);
        assert_eq!(parse_external_id(Some(&json!(null))), None);
        assert_eq!(parse_external_id(Some(&json!(false))), None);
        assert_eq!(parse_external_id(Some(&json!(true))), None);
        assert_eq!(parse_external_id(Some(&json!("   "))), None);
        assert_eq!(parse_external_id(Some(&json!("w-1"))), Some("w-1".into()));
        assert_eq!(parse_external_id(Some(&json!(42))), Some("42".into()));
    }

    #[test]
    fn parse_iso_utc_accepts_offsets_naive_and_date_only() {
        let base = "2026-06-10T10:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(parse_iso_utc("2026-06-10T10:00:00Z"), Some(base));
        assert_eq!(parse_iso_utc("2026-06-10T13:00:00+03:00"), Some(base));
        assert_eq!(parse_iso_utc("2026-06-10 13:00:00+0300"), Some(base));
        assert_eq!(parse_iso_utc("2026-06-10T10:00:00"), Some(base));
        assert_eq!(parse_iso_utc("2026-06-10 10:00"), Some(base));
        let frac = parse_iso_utc("2026-06-10T10:00:00.123456Z").unwrap();
        assert_eq!(frac.subsec_nanosecond(), 123_456_000);
        let midnight = "2026-06-10T00:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(parse_iso_utc("2026-06-10"), Some(midnight));
        assert_eq!(parse_iso_utc(""), None);
        assert_eq!(parse_iso_utc("not-a-timestamp"), None);
    }

    fn workout_at(
        id: i64,
        start: Option<DateTime>,
        end: Option<DateTime>,
        dur: Option<i64>,
    ) -> HevyWorkout {
        HevyWorkout {
            id,
            external_id: format!("w-{id}"),
            raw_payload_id: None,
            title: Some(format!("Session {id}")),
            description: None,
            start_time: start,
            end_time: end,
            duration_seconds: dur,
            hevy_updated_at: None,
            program: None,
            date: jiff::civil::date(2026, 6, 10),
            domain: DOMAIN.to_string(),
            source: "hevy_api".to_string(),
            exercises: Vec::new(),
        }
    }

    #[test]
    fn match_workouts_merges_overlapping_strength_and_skips_cardio_or_disjoint() {
        let day = jiff::civil::date(2026, 6, 10);
        let workouts = vec![
            workout_at(1, Some(day.at(18, 0, 0, 0)), None, Some(3600)),
            workout_at(2, Some(day.at(20, 0, 0, 0)), None, Some(1800)),
        ];
        let activities = vec![
            // Cardio overlaps workout 1 completely — must NOT match.
            ActivityTiming {
                index: 0,
                activity_type: "running".to_string(),
                start_time: Some(day.at(18, 0, 0, 0)),
                duration_seconds: Some(3600),
            },
            // Strength overlaps workout 1 by 45 min — matches workout 1.
            ActivityTiming {
                index: 1,
                activity_type: "strength_training".to_string(),
                start_time: Some(day.at(18, 10, 0, 0)),
                duration_seconds: Some(2700),
            },
            // Strength earlier in the day with no overlap — must NOT match.
            ActivityTiming {
                index: 2,
                activity_type: "strength_training".to_string(),
                start_time: Some(day.at(9, 0, 0, 0)),
                duration_seconds: Some(3600),
            },
        ];
        let matched = match_workouts_with_activities(&workouts, &activities);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched.get(&0), Some(&1));
    }

    #[test]
    fn match_workouts_picks_largest_overlap_one_to_one() {
        let day = jiff::civil::date(2026, 6, 10);
        let workouts = vec![
            workout_at(1, Some(day.at(18, 0, 0, 0)), None, Some(3600)),
            workout_at(2, Some(day.at(18, 50, 0, 0)), None, Some(3600)),
        ];
        let activities = vec![
            ActivityTiming {
                index: 0,
                activity_type: "strength_training".to_string(),
                start_time: Some(day.at(18, 5, 0, 0)),
                duration_seconds: Some(3300), // 18:05..19:00 -> 55m overlap w0, 10m overlap w1
            },
            ActivityTiming {
                index: 1,
                activity_type: "strength_training".to_string(),
                start_time: Some(day.at(19, 0, 0, 0)),
                duration_seconds: Some(2400), // 19:00..19:40 -> 0m w0, 40m w1
            },
        ];
        let matched = match_workouts_with_activities(&workouts, &activities);
        assert_eq!(matched.get(&0), Some(&0));
        assert_eq!(matched.get(&1), Some(&1));
    }

    #[test]
    fn match_workouts_handles_missing_duration_and_non_matching_points() {
        let day = jiff::civil::date(2026, 6, 10);
        let workouts = vec![workout_at(1, Some(day.at(18, 30, 0, 0)), None, None)];
        let activities = vec![
            ActivityTiming {
                index: 0,
                activity_type: "strength_training".to_string(),
                start_time: Some(day.at(18, 0, 0, 0)),
                duration_seconds: Some(3600),
            },
            ActivityTiming {
                index: 1,
                activity_type: "strength_training".to_string(),
                start_time: Some(day.at(12, 0, 0, 0)),
                duration_seconds: None,
            },
        ];
        let matched = match_workouts_with_activities(&workouts, &activities);
        assert_eq!(matched.get(&0), Some(&0));
    }
}
