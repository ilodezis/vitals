use async_trait::async_trait;
use jiff::civil::Date;
use jiff::SignedDuration;
use serde_json::json;
use std::sync::{Arc, Mutex};
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::raw_payload_service::{self, ReparseCallback, REJECTED_KEY};
use vitals_core::timeutils::now_local;

const HEVY_DOMAIN: &str = "workouts";
const HEVY_SOURCE: &str = "hevy_api";
const HAS_HEVY_CHILD: &str =
    "EXISTS (SELECT 1 FROM hevy_workouts w WHERE w.raw_payload_id = raw_payloads.id)";

async fn fresh() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

struct TestReparse {
    calls: Arc<Mutex<Vec<i64>>>,
    fail_external: Option<String>,
}

#[async_trait]
impl ReparseCallback for TestReparse {
    async fn reparse(&mut self, _conn: &mut Conn, raw: DbRow) -> CoreResult<()> {
        if let Some(id) = raw.int("id") {
            self.calls.lock().unwrap().push(id);
        }
        if let Some(fail) = &self.fail_external {
            if raw.str("external_id").as_deref() == Some(fail.as_str()) {
                return Err(CoreError::Validation("boom".to_string()));
            }
        }
        Ok(())
    }
}

async fn seed_raw(
    conn: &mut Conn,
    domain: &str,
    source: &str,
    external_id: &str,
    payload: serde_json::Value,
) -> i64 {
    let row = raw_payload_service::upsert_raw_payload(conn, domain, source, external_id, payload)
        .await
        .unwrap();
    row.int("id").unwrap()
}

async fn get_raw(conn: &mut Conn, id: i64) -> DbRow {
    conn.query_one("SELECT * FROM raw_payloads WHERE id = ?", params![id])
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn sweep_domain_reparses_a_pending_row_with_no_normalized_child() {
    let (_db, mut conn) = fresh().await;
    let raw_id = seed_raw(
        &mut conn,
        HEVY_DOMAIN,
        HEVY_SOURCE,
        "w-pending",
        json!({"ok": true}),
    )
    .await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut cb = TestReparse {
        calls: calls.clone(),
        fail_external: None,
    };
    let done = raw_payload_service::sweep_domain(&mut conn, HEVY_DOMAIN, HAS_HEVY_CHILD, &mut cb)
        .await
        .unwrap();
    assert_eq!(done, 1);
    assert_eq!(*calls.lock().unwrap(), vec![raw_id]);
    assert!(get_raw(&mut conn, raw_id)
        .await
        .datetime("processed_at")
        .is_some());
}

#[tokio::test]
async fn sweep_domain_skips_a_row_that_already_has_a_normalized_child() {
    let (_db, mut conn) = fresh().await;
    let raw_id = seed_raw(
        &mut conn,
        HEVY_DOMAIN,
        HEVY_SOURCE,
        "w-done",
        json!({"ok": true}),
    )
    .await;
    let d = Date::constant(2026, 6, 10);
    conn.execute(
        "INSERT INTO hevy_workouts (external_id, date, domain, raw_payload_id) VALUES (?, ?, ?, ?)",
        params!["w-done", d, HEVY_DOMAIN, raw_id],
    )
    .await
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut cb = TestReparse {
        calls: calls.clone(),
        fail_external: None,
    };
    let done = raw_payload_service::sweep_domain(&mut conn, HEVY_DOMAIN, HAS_HEVY_CHILD, &mut cb)
        .await
        .unwrap();
    assert_eq!(done, 0);
    assert!(calls.lock().unwrap().is_empty());
    assert!(get_raw(&mut conn, raw_id)
        .await
        .datetime("processed_at")
        .is_none());
}

#[tokio::test]
async fn sweep_domain_one_failure_does_not_abort_the_batch() {
    let (_db, mut conn) = fresh().await;
    let bad = seed_raw(
        &mut conn,
        HEVY_DOMAIN,
        HEVY_SOURCE,
        "w-bad",
        json!({"ok": true}),
    )
    .await;
    let good = seed_raw(
        &mut conn,
        HEVY_DOMAIN,
        HEVY_SOURCE,
        "w-good",
        json!({"ok": true}),
    )
    .await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut cb = TestReparse {
        calls: calls.clone(),
        fail_external: Some("w-bad".to_string()),
    };
    let done = raw_payload_service::sweep_domain(&mut conn, HEVY_DOMAIN, HAS_HEVY_CHILD, &mut cb)
        .await
        .unwrap();
    assert_eq!(done, 1);
    assert!(get_raw(&mut conn, bad)
        .await
        .datetime("processed_at")
        .is_none());
    assert!(get_raw(&mut conn, good)
        .await
        .datetime("processed_at")
        .is_some());
}

#[tokio::test]
async fn upsert_refreshes_and_resets_processed_at() {
    let (_db, mut conn) = fresh().await;
    let id = seed_raw(&mut conn, HEVY_DOMAIN, HEVY_SOURCE, "w-1", json!({"v": 1})).await;
    // Mark processed as if normalized.
    conn.execute(
        "UPDATE raw_payloads SET processed_at = ? WHERE id = ?",
        params![now_local(), id],
    )
    .await
    .unwrap();
    let refreshed = raw_payload_service::upsert_raw_payload(
        &mut conn,
        HEVY_DOMAIN,
        HEVY_SOURCE,
        "w-1",
        json!({"v": 2}),
    )
    .await
    .unwrap();
    assert_eq!(refreshed.int("id"), Some(id));
    assert_eq!(refreshed.json("payload"), Some(json!({"v": 2})));
    assert!(refreshed.datetime("processed_at").is_none());
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM raw_payloads", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(count, 1);
    let found = raw_payload_service::find_raw_payload(&mut conn, HEVY_DOMAIN, HEVY_SOURCE, "w-1")
        .await
        .unwrap();
    assert_eq!(found.and_then(|r| r.int("id")), Some(id));
}

#[tokio::test]
async fn reject_upload_closes_the_row_and_keeps_the_extraction() {
    let (_db, mut conn) = fresh().await;
    let id = seed_raw(
        &mut conn,
        "labs",
        "lab_parser",
        "labs/cancelled.png",
        json!({"date": "2026-06-10", "results": [{"marker": "TSH", "value": 2.1}]}),
    )
    .await;
    let ok = raw_payload_service::reject_upload(&mut conn, id, "labs")
        .await
        .unwrap();
    assert!(ok);
    let kept = get_raw(&mut conn, id).await;
    assert!(kept.datetime("processed_at").is_some());
    let payload = kept.json("payload").unwrap();
    assert_eq!(payload["results"], json!([{"marker": "TSH", "value": 2.1}]));
    assert!(payload.get(REJECTED_KEY).is_some());
}

#[tokio::test]
async fn reject_upload_refuses_another_domains_row() {
    let (_db, mut conn) = fresh().await;
    let id = seed_raw(
        &mut conn,
        "body_comp",
        "body_scan",
        "body/scan.png",
        json!({"metrics": []}),
    )
    .await;
    let ok = raw_payload_service::reject_upload(&mut conn, id, "labs")
        .await
        .unwrap();
    assert!(!ok);
    let row = get_raw(&mut conn, id).await;
    assert!(row.datetime("processed_at").is_none());
    assert!(row.json("payload").unwrap().get(REJECTED_KEY).is_none());
}

#[tokio::test]
async fn reject_upload_leaves_a_confirmed_row_alone() {
    let (_db, mut conn) = fresh().await;
    let id = seed_raw(
        &mut conn,
        "labs",
        "lab_parser",
        "labs/confirmed.png",
        json!({"results": []}),
    )
    .await;
    let stamped = now_local();
    conn.execute(
        "UPDATE raw_payloads SET processed_at = ? WHERE id = ?",
        params![stamped, id],
    )
    .await
    .unwrap();
    let ok = raw_payload_service::reject_upload(&mut conn, id, "labs")
        .await
        .unwrap();
    assert!(!ok);
    let row = get_raw(&mut conn, id).await;
    assert_eq!(row.datetime("processed_at"), Some(stamped));
    assert!(row.json("payload").unwrap().get(REJECTED_KEY).is_none());
}

#[tokio::test]
async fn reject_upload_unknown_id_is_false() {
    let (_db, mut conn) = fresh().await;
    assert!(
        !raw_payload_service::reject_upload(&mut conn, 987_654, "labs")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn sweep_respects_batch_limit_and_window() {
    let (_db, mut conn) = fresh().await;
    let old = seed_raw(&mut conn, HEVY_DOMAIN, HEVY_SOURCE, "w-old", json!({})).await;
    conn.execute(
        "UPDATE raw_payloads SET fetched_at = ? WHERE id = ?",
        params![
            now_local()
                .checked_sub(SignedDuration::from_hours(30 * 24))
                .unwrap(),
            old
        ],
    )
    .await
    .unwrap();
    for i in 0..3 {
        seed_raw(
            &mut conn,
            HEVY_DOMAIN,
            HEVY_SOURCE,
            &format!("w-{i}"),
            json!({}),
        )
        .await;
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut cb = TestReparse {
        calls: calls.clone(),
        fail_external: None,
    };
    let done = raw_payload_service::sweep_domain_opts(
        &mut conn,
        HEVY_DOMAIN,
        HAS_HEVY_CHILD,
        &mut cb,
        2,
        14,
    )
    .await
    .unwrap();
    assert_eq!(done, 2);
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert!(get_raw(&mut conn, old)
        .await
        .datetime("processed_at")
        .is_none());
}
