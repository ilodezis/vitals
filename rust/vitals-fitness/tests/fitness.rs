//! Ported service-level scenarios from the Python test suite:
//! `test_hevy_service.py`, `test_nutrition_service.py`,
//! `test_nutrition_macros.py`, `test_nutrition_web.py`,
//! `test_audit_fixes_glp1_nutrition.py`, `test_raw_payload_reparse.py` and
//! `test_conflict_engine.py` (nutrition parts).

use async_trait::async_trait;
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde_json::{json, Value};
use std::sync::Mutex;
use vitals_core::db::{Conn, Db, DbRowHelpers};
use vitals_core::migrate::ensure_schema;
use vitals_core::progression::ProgressionConfig;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::today_local;
use vitals_fitness::hevy_service::{self, HevyEventSource};
use vitals_fitness::nutrition_service::{self, MealUpdate, NewMeal};
use vitals_integrations::hevy::HevyError;
use vitals_runtime::RedisHandle;

async fn setup() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("in-memory sqlite");
    ensure_schema(&db).await.expect("schema");
    let conn = db.acquire().await.expect("conn");
    (db, conn)
}

// ── Hevy fixtures ────────────────────────────────────────────────────────────

fn exercise_set(index: i64, weight: f64, reps: i64, set_type: &str) -> Value {
    json!({
        "index": index,
        "type": set_type,
        "weight_kg": weight,
        "reps": reps,
        "distance_meters": null,
        "duration_seconds": null,
        "rpe": null,
    })
}

fn workout(
    wid: &str,
    start: &str,
    updated: &str,
    title: &str,
    template: &str,
    sets: Value,
) -> Value {
    let end = start.replace("T10", "T11");
    json!({
        "id": wid,
        "title": title,
        "description": "morning session",
        "start_time": start,
        "end_time": end,
        "updated_at": updated,
        "exercises": [{
            "index": 0,
            "title": "Bench Press (Barbell)",
            "exercise_template_id": template,
            "notes": "elbows tucked",
            "superset_id": null,
            "sets": sets,
        }],
    })
}

fn updated_event(workout: Value) -> Value {
    json!({"type": "updated", "workout": workout})
}

fn deleted_event(id: &str, at: &str) -> Value {
    json!({"type": "deleted", "id": id, "deleted_at": at})
}

struct FakeHevyClient {
    workouts: Vec<Value>,
    deleted: Vec<(String, String)>,
    since_calls: Mutex<Vec<String>>,
}

impl FakeHevyClient {
    fn new(workouts: Vec<Value>, deleted: Vec<(String, String)>) -> Self {
        Self {
            workouts,
            deleted,
            since_calls: Mutex::new(Vec::new()),
        }
    }

    fn since_calls(&self) -> Vec<String> {
        self.since_calls.lock().expect("mutex").clone()
    }
}

#[async_trait]
impl HevyEventSource for FakeHevyClient {
    fn is_configured(&self) -> bool {
        true
    }

    async fn fetch_workout_events(&self, since: &str) -> Result<Vec<Value>, HevyError> {
        self.since_calls
            .lock()
            .expect("mutex")
            .push(since.to_string());
        let mut events: Vec<Value> = self.workouts.iter().cloned().map(updated_event).collect();
        events.extend(self.deleted.iter().map(|(id, at)| deleted_event(id, at)));
        Ok(events)
    }
}

async fn count(conn: &mut Conn, table: &str) -> i64 {
    conn.query_one(&format!("SELECT COUNT(*) AS v FROM {table}"), vec![])
        .await
        .expect("count")
        .and_then(|row| row.int("v"))
        .unwrap_or(0)
}

// ── Hevy tests ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn sync_creates_workout_tree_and_links_raw_payload() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(
        vec![workout(
            "w1",
            "2026-06-10T10:00:00Z",
            "2026-06-10T11:00:00Z",
            "Day A — Push",
            "BENCH",
            json!([
                exercise_set(0, 80.0, 10, "normal"),
                exercise_set(1, 80.0, 9, "normal")
            ]),
        )],
        vec![],
    );
    let summary = hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("sync");

    assert_eq!(summary["fetched"], 1);
    assert_eq!(summary["created"], 1);
    assert_eq!(summary["updated"], 0);
    assert_eq!(summary["deleted"], 0);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["full"], true);
    assert_eq!(summary["total"], 1);

    let workouts = hevy_service::list_workouts(&mut conn, 50)
        .await
        .expect("list");
    assert_eq!(workouts.len(), 1);
    let w = &workouts[0];
    assert_eq!(w.external_id, "w1");
    assert_eq!(w.program.as_deref(), Some("A"));
    assert_eq!(w.exercises.len(), 1);
    assert_eq!(
        w.exercises[0].exercise_template_id.as_deref(),
        Some("BENCH")
    );
    assert_eq!(w.exercises[0].sets.len(), 2);

    let raw = conn
        .query_all("SELECT * FROM raw_payloads", vec![])
        .await
        .expect("raw");
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].opt_str("external_id").as_deref(), Some("w1"));
    assert!(raw[0].opt_str("processed_at").is_some());
    assert_eq!(w.raw_payload_id, raw[0].int("id"));

    let summary = hevy_service::workout_summary(w);
    assert_eq!(summary["date"], "2026-06-10");
    assert_eq!(summary["duration_min"], 60);
    assert_eq!(summary["working_sets"], 2);
    assert_eq!(summary["volume_kg"].as_f64(), Some(1520.0));
}

#[tokio::test]
async fn fractional_updated_at_still_skips_unchanged_workout() {
    let (_db, mut conn) = setup().await;
    let wk = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-10T11:00:00.123456Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );
    let client = FakeHevyClient::new(vec![wk], vec![]);
    hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("first");
    let summary = hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("second");
    assert_eq!(summary["skipped"], 1);
    assert_eq!(summary["updated"], 0);
}

#[tokio::test]
async fn sync_is_idempotent_and_skips_unchanged_workout() {
    let (_db, mut conn) = setup().await;
    let wk = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-10T11:00:00Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );
    let client = FakeHevyClient::new(vec![wk], vec![]);
    hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("first");
    let summary = hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("second");
    assert_eq!(summary["skipped"], 1);
    assert_eq!(summary["created"], 0);
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn changed_workout_is_renormalised_without_orphans() {
    let (_db, mut conn) = setup().await;
    let first = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-10T11:00:00Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );
    hevy_service::sync(&mut conn, &FakeHevyClient::new(vec![first], vec![]), false)
        .await
        .expect("first");

    let changed = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-10T12:30:00Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 82.5, 8, "normal")]),
    );
    let summary = hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(vec![changed], vec![]),
        false,
    )
    .await
    .expect("changed");
    assert_eq!(summary["updated"], 1);
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        1
    );
    assert_eq!(count(&mut conn, "hevy_exercises").await, 1);
    assert_eq!(count(&mut conn, "hevy_sets").await, 1);
    assert_eq!(count(&mut conn, "raw_payloads").await, 1);
}

#[tokio::test]
async fn working_weight_series_and_catalog() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(
        vec![
            workout(
                "w1",
                "2026-06-01T10:00:00Z",
                "2026-06-01T11:00:00Z",
                "Day A",
                "BENCH",
                json!([exercise_set(0, 80.0, 10, "normal")]),
            ),
            workout(
                "w2",
                "2026-06-08T10:00:00Z",
                "2026-06-08T11:00:00Z",
                "Day A",
                "BENCH",
                json!([exercise_set(0, 82.5, 8, "normal")]),
            ),
        ],
        vec![],
    );
    hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("sync");

    let series = hevy_service::working_weight_series(&mut conn, "BENCH")
        .await
        .expect("series");
    let weights: Vec<f64> = series
        .iter()
        .map(|point| point["weight_kg"].as_f64().unwrap_or(0.0))
        .collect();
    assert_eq!(weights, vec![80.0, 82.5]);
    assert_eq!(series[0]["date"], "2026-06-01");

    let catalog = hevy_service::exercise_catalog(&mut conn)
        .await
        .expect("catalog");
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0]["exercise_template_id"], "BENCH");
    assert_eq!(catalog[0]["sessions"], 2);
}

#[tokio::test]
async fn progression_advances_when_the_top_of_the_range_is_hit() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(
        vec![workout(
            "w1",
            "2026-06-08T10:00:00Z",
            "2026-06-08T11:00:00Z",
            "Day A",
            "BENCH",
            json!([
                exercise_set(0, 80.0, 12, "normal"),
                exercise_set(1, 80.0, 12, "normal"),
                exercise_set(2, 80.0, 12, "normal")
            ]),
        )],
        vec![],
    );
    hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("sync");

    let config = ProgressionConfig {
        rep_min: 8,
        rep_max: 12,
        increment_kg: 2.5,
        ..ProgressionConfig::default()
    };
    let verdict = hevy_service::progression_for_exercise(&mut conn, "BENCH", Some(&config))
        .await
        .expect("progression")
        .expect("verdict");
    assert_eq!(verdict.status, "advance");
    assert_eq!(verdict.suggested_weight_kg, Some(82.5));
}

#[tokio::test]
async fn workout_without_id_is_skipped() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(vec![json!({"id": "", "exercises": []})], vec![]);
    let summary = hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("sync");
    assert_eq!(summary["skipped"], 1);
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn first_sync_reads_from_epoch_and_later_ones_from_the_mark() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(
        vec![workout(
            "w1",
            "2026-06-10T10:00:00Z",
            "2026-06-10T11:00:00Z",
            "Day A",
            "BENCH",
            json!([exercise_set(0, 80.0, 10, "normal")]),
        )],
        vec![],
    );
    let first = hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("first");
    assert_eq!(first["full"], true);
    assert_eq!(
        client.since_calls(),
        vec!["1970-01-01T00:00:00Z".to_string()]
    );

    let mark = hevy_service::stored_since(&mut conn)
        .await
        .expect("mark")
        .expect("stored mark");
    let parsed = mark.parse::<Timestamp>().expect("parse mark");
    let lag = Timestamp::now().duration_since(parsed);
    assert!(lag > SignedDuration::from_hours(23) && lag < SignedDuration::from_hours(25));

    let second = hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("second");
    assert_eq!(second["full"], false);
    assert_eq!(
        client.since_calls().last().map(String::as_str),
        Some(mark.as_str())
    );
    assert_eq!(second["skipped"], 1);
}

#[tokio::test]
async fn force_reads_the_whole_feed_again() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(
        vec![workout(
            "w1",
            "2026-06-10T10:00:00Z",
            "2026-06-10T11:00:00Z",
            "Day A",
            "BENCH",
            json!([exercise_set(0, 80.0, 10, "normal")]),
        )],
        vec![],
    );
    hevy_service::sync(&mut conn, &client, false)
        .await
        .expect("first");
    let summary = hevy_service::sync(&mut conn, &client, true)
        .await
        .expect("force");
    assert_eq!(summary["full"], true);
    assert_eq!(
        client.since_calls().last().map(String::as_str),
        Some("1970-01-01T00:00:00Z")
    );
    assert_eq!(summary["updated"], 1);
}

#[tokio::test]
async fn a_failed_pass_does_not_move_the_mark() {
    let (_db, mut conn) = setup().await;
    conn.execute_simple(
        "CREATE TRIGGER fail_w2 BEFORE INSERT ON hevy_workouts \
         WHEN NEW.external_id = 'w2' BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .await
    .expect("trigger");
    let client = FakeHevyClient::new(
        vec![
            workout(
                "w1",
                "2026-06-10T10:00:00Z",
                "2026-06-10T11:00:00Z",
                "Day A",
                "BENCH",
                json!([exercise_set(0, 80.0, 10, "normal")]),
            ),
            workout(
                "w2",
                "2026-06-11T10:00:00Z",
                "2026-06-11T11:00:00Z",
                "Day A",
                "BENCH",
                json!([exercise_set(0, 80.0, 10, "normal")]),
            ),
        ],
        vec![],
    );
    conn.begin().await.expect("begin");
    let result = hevy_service::sync(&mut conn, &client, false).await;
    assert!(result.is_err());
    conn.rollback().await.expect("rollback");

    assert!(hevy_service::stored_since(&mut conn)
        .await
        .expect("mark")
        .is_none());
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn deleted_in_hevy_is_removed_and_stays_removed() {
    let (_db, mut conn) = setup().await;
    let keep = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-10T11:00:00Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );
    let other = workout(
        "w2",
        "2026-06-11T10:00:00Z",
        "2026-06-11T11:00:00Z",
        "Day B",
        "SQUAT",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );
    hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(vec![keep, other], vec![]),
        false,
    )
    .await
    .expect("seed");
    assert_eq!(
        hevy_service::list_workouts(&mut conn, 50)
            .await
            .unwrap()
            .len(),
        2
    );

    let summary = hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(
            vec![],
            vec![("w1".to_string(), "2026-06-12T09:00:00Z".to_string())],
        ),
        false,
    )
    .await
    .expect("delete");
    assert_eq!(summary["deleted"], 1);
    assert_eq!(summary["total"], 1);
    let remaining: Vec<String> = hevy_service::list_workouts(&mut conn, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.external_id)
        .collect();
    assert_eq!(remaining, vec!["w2".to_string()]);
    assert_eq!(count(&mut conn, "hevy_exercises").await, 1);
    assert_eq!(count(&mut conn, "hevy_sets").await, 1);

    let raw = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            vitals_core::params!["w1"],
        )
        .await
        .unwrap()
        .expect("raw w1");
    assert!(raw.opt_str("processed_at").is_some());
    assert_eq!(
        hevy_service::reparse_pending_default(&mut conn)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn deleted_workout_with_pending_payload_is_not_resurrected() {
    let (_db, mut conn) = setup().await;
    let wk = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-10T11:00:00Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );
    hevy_service::sync(&mut conn, &FakeHevyClient::new(vec![wk], vec![]), false)
        .await
        .expect("seed");
    conn.execute("UPDATE raw_payloads SET processed_at = NULL", vec![])
        .await
        .expect("reset processed");

    hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(
            vec![],
            vec![("w1".to_string(), "2026-06-12T09:00:00Z".to_string())],
        ),
        false,
    )
    .await
    .expect("delete");

    assert_eq!(
        hevy_service::reparse_pending_default(&mut conn)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn newest_event_per_workout_wins() {
    let (_db, mut conn) = setup().await;
    let wk = workout(
        "w1",
        "2026-06-10T10:00:00Z",
        "2026-06-11T11:00:00Z",
        "Day A",
        "BENCH",
        json!([exercise_set(0, 80.0, 10, "normal")]),
    );

    // An old delete: the workout came back after it, so it survives.
    let summary = hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(
            vec![wk.clone()],
            vec![("w1".to_string(), "2026-06-10T09:00:00Z".to_string())],
        ),
        false,
    )
    .await
    .expect("old delete");
    assert_eq!(summary["fetched"], 2);
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        1
    );

    // A delete after the last edit wins and removes it.
    let summary = hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(
            vec![wk],
            vec![("w1".to_string(), "2026-06-12T09:00:00Z".to_string())],
        ),
        true,
    )
    .await
    .expect("new delete");
    assert_eq!(summary["deleted"], 1);
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn delete_for_a_workout_never_imported_is_a_skip() {
    let (_db, mut conn) = setup().await;
    let summary = hevy_service::sync(
        &mut conn,
        &FakeHevyClient::new(
            vec![],
            vec![("ghost".to_string(), "2026-06-12T09:00:00Z".to_string())],
        ),
        false,
    )
    .await
    .expect("sync");
    assert_eq!(summary["deleted"], 0);
    assert_eq!(summary["skipped"], 1);
}

#[tokio::test]
async fn reparse_pending_recovers_a_pending_workout() {
    let (_db, mut conn) = setup().await;
    let raw = raw_payload_service::upsert_raw_payload(
        &mut conn,
        hevy_service::DOMAIN,
        "hevy_api",
        "w-reparse",
        json!({
            "id": "w-reparse",
            "title": "Push",
            "start_time": "2026-06-10T10:00:00Z",
            "updated_at": "2026-06-10T11:00:00Z",
            "exercises": [],
        }),
    )
    .await
    .expect("raw");
    let raw_id = raw.int("id").expect("raw id");

    assert_eq!(
        hevy_service::reparse_pending_default(&mut conn)
            .await
            .unwrap(),
        1
    );
    let workout = hevy_service::get_workout(&mut conn, "w-reparse")
        .await
        .unwrap()
        .expect("workout");
    assert_eq!(workout.raw_payload_id, Some(raw_id));
}

#[tokio::test]
async fn batched_exercise_history_matches_the_single_read() {
    let (_db, mut conn) = setup().await;
    let mut events = Vec::new();
    for (i, (weight, reps)) in [(80.0, 8i64), (82.5, 6), (85.0, 5)].iter().enumerate() {
        let day = format!("2026-03-{:02}T10:00:00Z", 1 + i * 3);
        let updated = format!("2026-03-{:02}T11:00:00Z", 1 + i * 3);
        for (tid, title, bump) in [("BENCH", "Bench", 0.0), ("OHP", "Press", -30.0)] {
            events.push(json!({
                "type": "updated",
                "workout": {
                    "id": format!("w{i}-{tid}"),
                    "title": "Push",
                    "start_time": day,
                    "updated_at": updated,
                    "exercises": [{
                        "index": 0,
                        "title": title,
                        "exercise_template_id": tid,
                        "notes": format!("{tid} {i}"),
                        "sets": [
                            exercise_set(0, 20.0, 10, "warmup"),
                            exercise_set(1, weight + bump, *reps, "normal"),
                        ],
                    }],
                },
            }));
        }
    }
    hevy_service::sync_events(&mut conn, &events, false)
        .await
        .expect("sync");

    let batched = hevy_service::exercise_sessions_by_template(&mut conn, None)
        .await
        .expect("batched");
    assert_eq!(batched.len(), 2);
    for tid in ["BENCH", "OHP"] {
        let sessions = batched.get(tid).expect("sessions");
        let series = hevy_service::series_from_sessions(sessions);
        assert_eq!(
            series,
            hevy_service::working_weight_series(&mut conn, tid)
                .await
                .unwrap()
        );
        assert_eq!(
            hevy_service::notes_from_sessions(sessions),
            Some(format!("{tid} 2"))
        );
        assert!(sessions
            .iter()
            .flat_map(|(_, sets, _)| sets)
            .all(|set| set.set_type == "normal"));
    }
    assert!(
        hevy_service::exercise_sessions_by_template(&mut conn, Some(&[]))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sync_job_sets_last_success_in_redis() {
    let db = Db::connect_memory().await.expect("db");
    ensure_schema(&db).await.expect("schema");
    let redis = RedisHandle::memory();
    let client = FakeHevyClient::new(
        vec![workout(
            "w1",
            "2026-06-10T10:00:00Z",
            "2026-06-10T11:00:00Z",
            "Day A",
            "BENCH",
            json!([exercise_set(0, 80.0, 10, "normal")]),
        )],
        vec![],
    );
    let summary = hevy_service::sync_job_with_client(&db, Some(&redis), &client)
        .await
        .expect("job")
        .expect("configured");
    assert_eq!(summary["created"], 1);
    let stored = redis
        .get(hevy_service::SYNC_SUCCESS_KEY)
        .await
        .expect("redis key");
    assert!(stored.parse::<i64>().is_ok());
}

#[tokio::test]
async fn phased_sync_fetches_outside_tx_and_apply_rolls_back_atomically() {
    let (_db, mut conn) = setup().await;
    let client = FakeHevyClient::new(
        vec![workout(
            "w1",
            "2026-06-10T10:00:00Z",
            "2026-06-10T11:00:00Z",
            "Day A",
            "BENCH",
            json!([exercise_set(0, 80.0, 10, "normal")]),
        )],
        vec![],
    );
    let watermark = hevy_service::prepare_sync(&mut conn, false)
        .await
        .expect("watermark");
    assert!(watermark.full);
    assert_eq!(watermark.since, hevy_service::EPOCH);
    // Network phase has no connection/transaction argument.
    let events = hevy_service::fetch_sync_events(&client, &watermark)
        .await
        .expect("fetch");
    assert_eq!(events.len(), 1);

    conn.execute_simple(
        "CREATE TRIGGER fail_apply BEFORE INSERT ON hevy_workouts \
         WHEN NEW.external_id = 'w1' BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .await
    .expect("trigger");
    conn.commit().await.expect("commit trigger");
    conn.begin().await.expect("begin");
    let result = hevy_service::apply_fetched(&mut conn, &events, &watermark, false).await;
    assert!(result.is_err());
    conn.rollback().await.expect("rollback");
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        0
    );
    assert!(hevy_service::stored_since(&mut conn)
        .await
        .expect("mark")
        .is_none());

    conn.execute_simple("DROP TRIGGER fail_apply")
        .await
        .expect("drop trigger");
    conn.begin().await.expect("begin");
    let summary = hevy_service::apply_fetched(&mut conn, &events, &watermark, false)
        .await
        .expect("apply");
    conn.commit().await.expect("commit");
    assert_eq!(summary["created"], 1);
    assert!(hevy_service::stored_since(&mut conn)
        .await
        .expect("mark")
        .is_some());
}

struct FailingHevyClient;

#[async_trait]
impl HevyEventSource for FailingHevyClient {
    fn is_configured(&self) -> bool {
        true
    }

    async fn fetch_workout_events(&self, _since: &str) -> Result<Vec<Value>, HevyError> {
        Err(HevyError::Request("network boom".to_string()))
    }
}

#[tokio::test]
async fn failed_fetch_phase_writes_nothing_and_keeps_the_old_mark() {
    let (_db, mut conn) = setup().await;
    let watermark = hevy_service::prepare_sync(&mut conn, false)
        .await
        .expect("watermark");
    let err = hevy_service::fetch_sync_events(&FailingHevyClient, &watermark)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("network boom"), "{err}");
    assert_eq!(
        hevy_service::workout_count(&mut conn, None).await.unwrap(),
        0
    );
    assert!(hevy_service::stored_since(&mut conn)
        .await
        .expect("mark")
        .is_none());
}

// ── Nutrition tests ─────────────────────────────────────────────────────────

fn cfg() -> vitals_core::config::CoreConfig {
    vitals_core::config::CoreConfig::defaults()
}

async fn log(
    conn: &mut Conn,
    on_date: Date,
    name: &str,
    calories: Option<f64>,
    protein_g: Option<f64>,
) -> vitals_fitness::nutrition_service::MealLog {
    let mut meal = NewMeal::new(on_date, name);
    meal.calories = calories;
    meal.protein_g = protein_g;
    nutrition_service::log_meal(conn, &meal)
        .await
        .expect("log meal")
}

#[tokio::test]
async fn log_meal_creates_row() {
    let (_db, mut conn) = setup().await;
    let day = jiff::civil::date(2026, 6, 1);
    let mut meal = NewMeal::new(day, "2 eggs, toast");
    meal.eaten_at = Some(jiff::civil::time(8, 30, 0, 0));
    meal.calories = Some(350.0);
    meal.protein_g = Some(20.0);
    meal.fat_g = Some(12.0);
    meal.carbs_g = Some(30.0);
    let row = nutrition_service::log_meal(&mut conn, &meal)
        .await
        .expect("log");
    assert!(row.id > 0);
    assert_eq!(row.name, "2 eggs, toast");
    assert_eq!(row.calories, Some(350.0));
    assert_eq!(row.domain, "nutrition");
    assert_eq!(row.source, "manual");
}

#[tokio::test]
async fn multiple_meals_same_day_update_and_delete() {
    let (_db, mut conn) = setup().await;
    let day = jiff::civil::date(2026, 6, 2);
    for (name, kcal) in [("breakfast", 300.0), ("lunch", 500.0), ("dinner", 600.0)] {
        log(&mut conn, day, name, Some(kcal), None).await;
    }
    let meals = nutrition_service::list_meals_for_date(&mut conn, day)
        .await
        .expect("list");
    assert_eq!(meals.len(), 3);

    let updated = nutrition_service::update_meal(
        &mut conn,
        meals[0].id,
        &MealUpdate {
            on_date: day,
            name: "updated".to_string(),
            eaten_at: None,
            calories: Some(200.0),
            protein_g: None,
            fat_g: None,
            carbs_g: None,
            note: None,
        },
    )
    .await
    .expect("update")
    .expect("row");
    assert_eq!(updated.name, "updated");
    assert_eq!(updated.calories, Some(200.0));

    assert!(nutrition_service::delete_meal(&mut conn, updated.id)
        .await
        .unwrap());
    assert!(!nutrition_service::delete_meal(&mut conn, 999_999)
        .await
        .unwrap());
    assert_eq!(
        nutrition_service::list_meals_for_date(&mut conn, day)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn daily_summary_totals_and_on_track_states() {
    let (_db, mut conn) = setup().await;
    let day = jiff::civil::date(2026, 6, 5);
    log(&mut conn, day, "meal1", Some(600.0), Some(50.0)).await;
    log(&mut conn, day, "meal2", Some(700.0), Some(60.0)).await;
    log(&mut conn, day, "meal3", Some(300.0), Some(50.0)).await;
    let summary = nutrition_service::daily_summary(&mut conn, day, &cfg())
        .await
        .expect("summary");
    assert_eq!(summary["meal_count"], 3);
    assert_eq!(summary["totals"]["calories"].as_f64(), Some(1600.0));
    assert_eq!(summary["totals"]["protein_g"].as_f64(), Some(160.0));
    assert_eq!(summary["on_track"]["calories"], true);
    assert_eq!(summary["on_track"]["protein"], true);

    let under = jiff::civil::date(2026, 6, 6);
    log(&mut conn, under, "snack", Some(500.0), Some(20.0)).await;
    let summary = nutrition_service::daily_summary(&mut conn, under, &cfg())
        .await
        .expect("under");
    assert_eq!(summary["on_track"]["calories"], false);
    assert_eq!(summary["on_track"]["protein"], false);

    let over = jiff::civil::date(2026, 6, 7);
    log(&mut conn, over, "feast", Some(2000.0), Some(200.0)).await;
    let summary = nutrition_service::daily_summary(&mut conn, over, &cfg())
        .await
        .expect("over");
    assert_eq!(summary["on_track"]["calories"], false);
    assert_eq!(summary["on_track"]["protein"], true);
}

#[tokio::test]
async fn nutrition_summary_period_and_macro_shares() {
    let (_db, mut conn) = setup().await;
    let d1 = jiff::civil::date(2026, 6, 10);
    let d2 = jiff::civil::date(2026, 6, 11);
    log(&mut conn, d1, "day1-meal", Some(1500.0), Some(100.0)).await;
    log(&mut conn, d2, "day2-meal", Some(1400.0), Some(120.0)).await;

    let summary = nutrition_service::nutrition_summary(&mut conn, d1, d2, &cfg())
        .await
        .expect("period");
    assert_eq!(summary["meal_count"], 2);
    assert_eq!(summary["days_with_logs"], 2);
    assert_eq!(summary["totals"]["calories"].as_f64(), Some(2900.0));
    assert_eq!(summary["totals"]["protein_g"].as_f64(), Some(220.0));
    let per_day = summary["per_day"].as_array().expect("per_day");
    assert_eq!(per_day.len(), 2);
    assert_eq!(per_day[0]["date"], "2026-06-10");
    assert_eq!(per_day[0]["calories"].as_f64(), Some(1500.0));
    assert_eq!(summary["on_track"], Value::Null);

    let empty = nutrition_service::nutrition_summary(&mut conn, d1, d1, &cfg())
        .await
        .expect("single day with logs");
    assert_eq!(empty["days_with_logs"], 1);
    assert!(!empty["on_track"].is_null());
}

#[tokio::test]
async fn meals_default_time_and_date_range_filters() {
    let (_db, mut conn) = setup().await;
    let day = jiff::civil::date(2026, 6, 8);
    let row = log(&mut conn, day, "no time given", None, None).await;
    assert_eq!(row.eaten_at, None);

    for (day, name) in [
        (jiff::civil::date(2026, 6, 1), "a"),
        (jiff::civil::date(2026, 6, 5), "b"),
        (jiff::civil::date(2026, 6, 10), "c"),
    ] {
        log(&mut conn, day, name, None, None).await;
    }
    let meals = nutrition_service::list_meals(
        &mut conn,
        Some(jiff::civil::date(2026, 6, 3)),
        Some(jiff::civil::date(2026, 6, 7)),
    )
    .await
    .expect("range");
    assert_eq!(meals.len(), 1);
    assert_eq!(meals[0].name, "b");
}

#[tokio::test]
async fn negative_calories_are_rejected_and_resolve_today_matches_the_shape() {
    let (_db, mut conn) = setup().await;
    let day = today_local();
    let mut bad = NewMeal::new(day, "impossible");
    bad.calories = Some(-1.0);
    assert!(matches!(
        nutrition_service::log_meal(&mut conn, &bad).await,
        Err(vitals_core::CoreError::Validation(_))
    ));

    log(&mut conn, day, "Test meal", Some(500.0), Some(40.0)).await;
    let items = nutrition_service::resolve_today(&mut conn)
        .await
        .expect("resolver");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["calories"].as_f64(), Some(500.0));
    assert_eq!(items[0]["protein_g"].as_f64(), Some(40.0));

    let empty_day = day - 1.day();
    let summary = nutrition_service::daily_summary(&mut conn, empty_day, &cfg())
        .await
        .expect("empty");
    assert_eq!(summary["totals"]["calories"].as_f64(), Some(0.0));
}

#[tokio::test]
async fn day_end_rule_skips_mid_day_raises_and_auto_clears() {
    let (_db, mut conn) = setup().await;
    vitals_core::conflict_registrations::register_all_resolvers();
    let rule_id = conn
        .insert(
            "INSERT INTO conflict_rules \
             (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, params, active) \
             VALUES ('soft_warn', 'nutrition', ?, 'nutrition', ?, 'warn', 'test day-end rule', ?, 1) \
             RETURNING id",
            vec![
                json!({}).into(),
                json!({"calories": {"$lt": 800}}).into(),
                json!({"day_end_only": true}).into(),
            ],
        )
        .await
        .expect("rule");
    assert!(rule_id > 0);

    let today = today_local();
    log(&mut conn, today, "breakfast", Some(300.0), Some(20.0)).await;
    let live = vitals_core::conflict_engine::evaluate(&mut conn, "nutrition", None, false)
        .await
        .unwrap();
    assert!(
        live.is_empty(),
        "mid-day total must not fire a day-end rule"
    );

    let day_end = vitals_core::conflict_engine::evaluate(&mut conn, "nutrition", None, true)
        .await
        .unwrap();
    assert!(day_end.iter().any(|v| v.message == "test day-end rule"));

    nutrition_service::enforce_day_end_rules(&mut conn, Some(today))
        .await
        .expect("enforce");
    let active = vitals_core::alerts_service::list_active(&mut conn, Some("nutrition"))
        .await
        .unwrap();
    assert!(active
        .iter()
        .any(|alert| alert.opt_str("message").as_deref() == Some("test day-end rule")));

    log(&mut conn, today, "dinner", Some(700.0), Some(50.0)).await;
    nutrition_service::enforce_day_end_rules(&mut conn, Some(today))
        .await
        .expect("enforce clear");
    let active = vitals_core::alerts_service::list_active(&mut conn, Some("nutrition"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|alert| alert.opt_str("message").as_deref() == Some("test day-end rule")));
}

#[tokio::test]
async fn real_glp1_low_intake_rules_are_day_end_only() {
    let (_db, mut conn) = setup().await;
    vitals_core::conflict_registrations::register_all_resolvers();
    vitals_core::conflict_catalog::sync_catalog(&mut conn)
        .await
        .expect("catalog");
    conn.execute(
        "INSERT INTO glp1_dose_phases (start_date, drug, dose_mg) VALUES (?, 'semaglutide', 1.0)",
        vitals_core::params![today_local()],
    )
    .await
    .expect("phase");

    let empty = vitals_core::conflict_engine::evaluate(&mut conn, "nutrition", None, true)
        .await
        .unwrap();
    assert!(!empty
        .iter()
        .any(|v| v.message.contains("Низкое потребление белка")));

    log(
        &mut conn,
        today_local(),
        "breakfast",
        Some(300.0),
        Some(20.0),
    )
    .await;
    let live = vitals_core::conflict_engine::evaluate(&mut conn, "nutrition", None, false)
        .await
        .unwrap();
    assert!(!live
        .iter()
        .any(|v| v.message.contains("Очень низкое потребление калорий")));

    let day_end = vitals_core::conflict_engine::evaluate(&mut conn, "nutrition", None, true)
        .await
        .unwrap();
    let messages: Vec<String> = day_end.into_iter().map(|v| v.message).collect();
    assert!(messages
        .iter()
        .any(|m| m.contains("Очень низкое потребление калорий")));
    assert!(messages
        .iter()
        .any(|m| m.contains("Низкое потребление белка")));
}

#[tokio::test]
async fn day_end_job_runs_against_the_real_database() {
    let db = Db::connect_memory().await.expect("db");
    ensure_schema(&db).await.expect("schema");
    let violations = nutrition_service::day_end_job(&db, None)
        .await
        .expect("job");
    assert!(violations.is_empty());
}
