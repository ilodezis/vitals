mod common;

use jiff::civil::{Date, DateTime};
use jiff::{SignedDuration, ToSpan};
use serde_json::json;
use std::sync::Arc;
use vitals_core::alerts_service;
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_garmin::garmin_service::{get_daily, pulse_job, GarminError};
use vitals_garmin::garmin_weight_service::*;
use vitals_garmin::models::*;
use vitals_garmin::weight_bridge::install_garmin_weight_hooks;
use vitals_weight::weight_service::{self, WeightLog};

use common::*;

/// Weight tests run on the configured "now" day (all fixtures share one day).
fn day() -> Date {
    now().date()
}

fn sub_days(d: Date, n: i64) -> Date {
    d.checked_sub(n.days()).unwrap()
}

fn add_mins(dt: DateTime, n: i64) -> DateTime {
    dt.checked_add(SignedDuration::from_mins(n)).unwrap()
}

fn add_hours(dt: DateTime, n: i64) -> DateTime {
    dt.checked_add(SignedDuration::from_hours(n)).unwrap()
}

fn sub_dt_days(dt: DateTime, n: i64) -> DateTime {
    dt.checked_sub(SignedDuration::from_hours(n * 24)).unwrap()
}

async fn manual(conn: &mut Conn, weight_kg: f64, on_date: Date) -> WeightLog {
    install_garmin_weight_hooks();
    weight_service::log_weight(conn, on_date, weight_kg, "manual", None, None, false)
        .await
        .unwrap()
}

async fn outbox(conn: &mut Conn, on_date: Date) -> GarminWeightExport {
    let row = conn
        .query_one(
            "SELECT * FROM garmin_weight_exports WHERE date = ?",
            vec![on_date.into()],
        )
        .await
        .unwrap()
        .expect("outbox row");
    GarminWeightExport::from_row(&row).unwrap()
}

async fn outbox_opt(conn: &mut Conn, on_date: Date) -> Option<GarminWeightExport> {
    let row = conn
        .query_one(
            "SELECT * FROM garmin_weight_exports WHERE date = ?",
            vec![on_date.into()],
        )
        .await
        .unwrap();
    row.map(|r| GarminWeightExport::from_row(&r).unwrap())
}

#[allow(clippy::too_many_arguments)]
async fn insert_outbox(
    conn: &mut Conn,
    on_date: Date,
    status: &str,
    weight_kg: f64,
    measured_at: DateTime,
    remote_weight_kg: Option<f64>,
    remote_owned: bool,
    next_attempt_at: Option<DateTime>,
) {
    let now = now();
    let params = vec![
        on_date.into(),
        SqlVal::Float(weight_kg),
        SqlVal::DateTime(measured_at),
        status.into(),
        SqlVal::float_opt(remote_weight_kg),
        SqlVal::Bool(remote_owned),
        match next_attempt_at {
            Some(dt) => SqlVal::DateTime(dt),
            None => SqlVal::NullDateTime,
        },
        SqlVal::DateTime(now),
        SqlVal::DateTime(now),
    ];
    conn.execute(
        "INSERT INTO garmin_weight_exports \
         (date, weight_kg, measured_at, status, remote_weight_kg, remote_owned, next_attempt_at, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params,
    )
    .await
    .unwrap();
}

fn upstream(msg: &str) -> GarminError {
    GarminError::Upstream(msg.to_string())
}

#[tokio::test]
async fn export_is_opt_in_and_enabling_only_queues_locally() {
    let (_db, mut conn) = test_db().await;
    install_garmin_weight_hooks();
    manual(&mut conn, 84.5, day()).await;
    assert!(!is_enabled(&mut conn).await.unwrap());
    assert!(outbox_opt(&mut conn, day()).await.is_none());

    let client = FakeWeightClient::new(vec![]);
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    let row = outbox(&mut conn, day()).await;
    assert!(is_enabled(&mut conn).await.unwrap());
    assert_eq!(row.status, WEIGHT_EXPORT_PENDING);
    assert_eq!(row.weight_kg, 84.5);
    assert!(row.weight_log_id.is_some());
    assert!(client.add_calls().is_empty());
}

#[tokio::test]
async fn latest_weight_posts_once_then_stays_idempotent() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, sub_days(day(), 1)).await;
    let latest = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);

    let first = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    let second = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();

    assert_eq!(first.status, WEIGHT_EXPORT_SENT);
    assert!(first.sent);
    assert_eq!(first.date, Some(day()));
    assert_eq!(second.status, WEIGHT_EXPORT_SENT);
    assert!(!second.sent);
    assert_eq!(client.add_calls().len(), 1);
    let (weight, dispatched_at) = client.add_calls()[0];
    assert_eq!(weight, 84.5);
    assert_eq!(
        dispatched_at
            .date()
            .at(dispatched_at.hour(), dispatched_at.minute(), 0, 0),
        now()
    );
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.weight_log_id, Some(latest.id));
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("100"));
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM garmin_weight_exports", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(count, 1);
    assert_marker(&(client.add_calls()[0].1));
}

#[tokio::test]
async fn equal_preexisting_garmin_weight_skips_post_and_is_not_owned() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![json!({"samplePk": 77, "weight": 84500})]);
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert!(!result.sent);
    assert!(client.add_calls().is_empty());
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_MATCHED);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("77"));
    assert!(!row.remote_owned);
}

#[tokio::test]
async fn same_day_correction_replaces_only_vitals_owned_record() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, day()).await;
    let client = FakeWeightClient::new(vec![]);
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    manual(&mut conn, 84.0, day()).await;
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), false, false)
        .await
        .unwrap();

    assert!(result.sent);
    assert_eq!(client.delete_calls(), vec![("100".to_string(), day())]);
    let state = client.state();
    let rows = state
        .lock()
        .unwrap()
        .rows
        .get(&day())
        .cloned()
        .unwrap_or_default();
    assert_eq!(rows[0]["weight"], json!(84000.0));
    let row = outbox(&mut conn, day()).await;
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("101"));
    assert_eq!(row.weight_kg, 84.0);
}

#[tokio::test]
async fn correction_never_deletes_matching_record_vitals_did_not_create() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, day()).await;
    let client = FakeWeightClient::new(vec![json!({"samplePk": "external", "weight": 85000})]);
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    manual(&mut conn, 84.0, day()).await;
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_CONFLICT);
    assert!(client.delete_calls().is_empty());
    assert!(client.add_calls().is_empty());
    let state = client.state();
    assert_eq!(
        state.lock().unwrap().rows[&day()][0]["weight"],
        json!(85000)
    );
}

#[tokio::test]
async fn accepted_post_followed_by_timeout_stays_unverified_without_duplicate() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    client.state().lock().unwrap().raise_after_add = Some(upstream("TimeoutError: response lost"));

    let failed = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(failed.status, WEIGHT_EXPORT_UNVERIFIED);
    assert_eq!(client.add_calls().len(), 1);

    client.state().lock().unwrap().raise_after_add = None;
    let recovered = export_latest(&mut conn, &client, Some(add_mins(now(), 15)), false, false)
        .await
        .unwrap();
    assert_eq!(recovered.status, WEIGHT_EXPORT_UNVERIFIED);
    assert!(!recovered.sent);
    assert_eq!(client.add_calls().len(), 1);
}

#[tokio::test]
async fn failure_sets_backoff_and_warn_alert_without_fetch_inside_window() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    client.state().lock().unwrap().fail_fetch = Some(upstream("RuntimeError: Garmin unavailable"));

    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    let row = outbox(&mut conn, day()).await;
    assert_eq!(result.status, WEIGHT_EXPORT_FAILED);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.next_attempt_at, Some(add_mins(now(), 15)));
    assert!(row
        .last_error
        .as_deref()
        .unwrap_or("")
        .contains("Garmin unavailable"));
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert_eq!(
        alerts
            .iter()
            .filter_map(|a| a.opt_str("alert_key"))
            .collect::<Vec<_>>(),
        vec![ALERT_KEY.to_string()]
    );

    client.state().lock().unwrap().fail_fetch = None;
    export_latest(&mut conn, &client, Some(add_mins(now(), 14)), false, false)
        .await
        .unwrap();
    assert_eq!(client.fetch_calls().len(), 1);
}

#[tokio::test]
async fn export_uses_live_freshness_and_retry_preferences() {
    let (_db, mut conn) = test_db().await;
    vitals_settings::prefs::set_prefs(
        &mut conn,
        json!({"garmin_weight_export_minutes": 20, "garmin_weight_max_age_days": 1}),
    )
    .await
    .unwrap();
    manual(&mut conn, 84.5, sub_days(day(), 2)).await;
    let client = FakeWeightClient::new(vec![]);
    client.state().lock().unwrap().fail_fetch = Some(upstream("RuntimeError: must stay local"));
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, "empty");
    assert!(!result.sent);
    assert!(client.fetch_calls().is_empty());

    manual(&mut conn, 84.0, day()).await;
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_FAILED);
    assert_eq!(
        outbox(&mut conn, day()).await.next_attempt_at,
        Some(add_mins(now(), 20))
    );
}

#[tokio::test]
async fn latest_garmin_import_is_not_echoed_and_older_manual_is_not_backfilled() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, sub_days(day(), 1)).await;
    weight_service::log_weight(&mut conn, day(), 84.5, "garmin_api", None, None, false)
        .await
        .unwrap();
    let client = FakeWeightClient::new(vec![]);
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, "empty");
    assert!(client.fetch_calls().is_empty());
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_SKIPPED);
    assert!(row.weight_log_id.is_some());
}

#[tokio::test]
async fn stale_weight_is_not_exported() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, sub_days(day(), 31)).await;
    let client = FakeWeightClient::new(vec![]);
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, "empty");
    assert!(client.fetch_calls().is_empty());
}

#[tokio::test]
async fn malformed_nonempty_remote_day_fails_closed() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![serde_json::Value::Null]);
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_CONFLICT);
    assert!(client.add_calls().is_empty());
}

#[tokio::test]
async fn unverified_never_claims_or_deletes_a_readback_record() {
    let (_db, mut conn) = test_db().await;
    let local = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]).with_no_response_pk();
    client.state().lock().unwrap().fail_readback =
        Some(upstream("RuntimeError: read-back unavailable"));
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);

    client.state().lock().unwrap().fail_readback = None;
    client.state().lock().unwrap().rows.insert(
        day(),
        vec![
            json!({"samplePk": "external-match", "weight": 84500}),
            json!({"samplePk": "external-other", "weight": 85000}),
        ],
    );
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 15)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    assert!(!outbox(&mut conn, day()).await.remote_owned);

    weight_service::delete_weight_log(&mut conn, local.id)
        .await
        .unwrap();
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 16)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    assert!(client.delete_calls().is_empty());
}

#[tokio::test]
async fn delete_pending_without_verified_ownership_never_deletes_by_weight() {
    let (_db, mut conn) = test_db().await;
    insert_outbox(
        &mut conn,
        day(),
        WEIGHT_EXPORT_DELETE_PENDING,
        84.5,
        now(),
        Some(84.5),
        false,
        None,
    )
    .await;
    let client = FakeWeightClient::new(vec![json!({"samplePk": "external", "weight": 84500})]);
    let result = export_latest(&mut conn, &client, Some(now()), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_DELETE_FAILED);
    assert!(client.delete_calls().is_empty());
}

#[tokio::test]
async fn owned_record_next_to_foreign_record_blocks_correction() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, day()).await;
    let client = FakeWeightClient::new(vec![]);
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    client
        .state()
        .lock()
        .unwrap()
        .rows
        .get_mut(&day())
        .unwrap()
        .push(json!({"samplePk": "external", "weight": 86000}));
    manual(&mut conn, 84.0, day()).await;
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_CONFLICT);
    assert!(client.delete_calls().is_empty());
    assert_eq!(client.add_calls().len(), 1);
}

#[tokio::test]
async fn successful_post_with_failed_readback_stays_unverified_without_retry() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]).with_no_response_pk();
    client.state().lock().unwrap().fail_readback =
        Some(upstream("RuntimeError: read-back unavailable"));
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    assert_eq!(client.add_calls().len(), 1);

    client.state().lock().unwrap().fail_readback = None;
    client.state().lock().unwrap().rows.insert(day(), vec![]);
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 15)), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    assert_eq!(client.add_calls().len(), 1);
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 16)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    assert_eq!(client.add_calls().len(), 1);
}

#[tokio::test]
async fn unverified_dispatch_marker_survives_rollback_and_blocks_duplicate() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]).with_no_response_pk();
    let _ = conn.begin().await;
    let first = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(first.status, WEIGHT_EXPORT_UNVERIFIED);
    assert_eq!(client.add_calls().len(), 1);
    let _ = conn.rollback().await;
    assert_eq!(
        outbox(&mut conn, day()).await.status,
        WEIGHT_EXPORT_UNVERIFIED
    );
    client.state().lock().unwrap().rows.insert(day(), vec![]);
    let second = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(second.status, WEIGHT_EXPORT_UNVERIFIED);
    assert_eq!(client.add_calls().len(), 1);
}

#[tokio::test]
async fn response_sample_pk_establishes_ownership_without_readback() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    client.state().lock().unwrap().fail_readback =
        Some(upstream("RuntimeError: must not be needed"));
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_SENT);
    let row = outbox(&mut conn, day()).await;
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("100"));
    assert_eq!(client.fetch_calls().len(), 1);
}

#[tokio::test]
async fn response_sample_pk_ownership_survives_caller_rollback() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_SENT);
    let _ = conn.rollback().await;
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_SENT);
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("100"));
}

#[tokio::test]
async fn normal_204_response_claims_exact_timestamped_readback() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![])
        .with_no_response_pk()
        .with_correlation();
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_SENT);
    assert!(result.sent);
    let row = outbox(&mut conn, day()).await;
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("100"));
    assert_eq!(client.add_calls().len(), 1);
    assert_eq!(client.fetch_calls().len(), 2);
}

#[tokio::test]
async fn readback_requires_every_exact_correlation_field() {
    type Mutation = Arc<dyn Fn(&mut serde_json::Value) + Send + Sync>;
    let mutations: Vec<(&str, Mutation)> = vec![
        (
            "timestamp_plus_one",
            Arc::new(|v: &mut serde_json::Value| {
                v["timestampGMT"] = json!(v["timestampGMT"].as_i64().unwrap() + 1);
            }),
        ),
        (
            "timestamp_string",
            Arc::new(|v: &mut serde_json::Value| {
                v["timestampGMT"] = json!(v["timestampGMT"].as_i64().unwrap().to_string());
            }),
        ),
        (
            "wrong_source",
            Arc::new(|v: &mut serde_json::Value| {
                v["sourceType"] = json!("FITNESS_DEVICE");
            }),
        ),
        (
            "missing_sample_pk",
            Arc::new(|v: &mut serde_json::Value| {
                v.as_object_mut().unwrap().remove("samplePk");
            }),
        ),
        (
            "one_gram_difference",
            Arc::new(|v: &mut serde_json::Value| {
                v["weight"] = json!(v["weight"].as_f64().unwrap() + 1.0);
            }),
        ),
    ];
    for (name, mutation) in mutations {
        let (_db, mut conn) = test_db().await;
        manual(&mut conn, 84.5, day()).await;
        let client = FakeWeightClient::new(vec![])
            .with_no_response_pk()
            .with_correlation();
        client.state().lock().unwrap().mutate_added = Some(mutation);
        let result = export_latest(&mut conn, &client, Some(now()), false, false)
            .await
            .unwrap();
        assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED, "{name}");
        let row = outbox(&mut conn, day()).await;
        assert!(!row.remote_owned, "{name}");
        assert!(row.remote_sample_pk.is_none(), "{name}");
        assert_eq!(client.add_calls().len(), 1, "{name}");
    }
}

#[tokio::test]
async fn legacy_zero_millisecond_timestamp_can_never_establish_ownership() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    let row = outbox(&mut conn, day()).await;
    // persist status changes through the normal export flow by exporting a fake
    // preexisting legacy-looking record.
    let client = FakeWeightClient::new(vec![json!({
        "samplePk": "legacy-looking",
        "weight": 84500,
        "sourceType": "MANUAL",
        "timestampGMT": dispatch_timestamp_ms(now())
    })]);
    conn.execute(
        "UPDATE garmin_weight_exports SET status = ?, measured_at = ?, remote_weight_kg = ?, \
         remote_sample_pk = NULL, remote_owned = 0 WHERE id = ?",
        vec![
            WEIGHT_EXPORT_UNVERIFIED.into(),
            SqlVal::DateTime(now()),
            SqlVal::Float(84.5),
            row.id.into(),
        ],
    )
    .await
    .unwrap();
    let result = export_latest(&mut conn, &client, Some(now()), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    let row = outbox(&mut conn, day()).await;
    assert!(!row.remote_owned);
    assert!(row.remote_sample_pk.is_none());
    assert!(client.add_calls().is_empty());
}

#[tokio::test]
async fn exact_204_entry_next_to_foreign_entry_is_never_claimed() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![])
        .with_no_response_pk()
        .with_correlation();
    client.state().lock().unwrap().extra_foreign_on_readback =
        Some(json!({"samplePk": "foreign", "weight": 83000, "sourceType": "MANUAL"}));
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    let row = outbox(&mut conn, day()).await;
    assert!(!row.remote_owned);
    assert!(row.remote_sample_pk.is_none());
}

#[tokio::test]
async fn timed_out_post_later_claims_its_exact_timestamped_record() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![])
        .with_no_response_pk()
        .with_correlation();
    client.state().lock().unwrap().raise_after_add = Some(upstream("TimeoutError: response lost"));
    let first = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(first.status, WEIGHT_EXPORT_UNVERIFIED);
    client.state().lock().unwrap().raise_after_add = None;
    let second = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(second.status, WEIGHT_EXPORT_SENT);
    let row = outbox(&mut conn, day()).await;
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("100"));
    assert_eq!(client.add_calls().len(), 1);
}

#[tokio::test]
async fn delete_owned_latest_removes_remote_and_never_backfills_older_weight() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, sub_days(day(), 1)).await;
    let latest = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert!(weight_service::delete_weight_log(&mut conn, latest.id)
        .await
        .unwrap());
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_DELETED);
    assert_eq!(client.delete_calls(), vec![("100".to_string(), day())]);
    assert_eq!(client.add_calls().len(), 1);
    assert!(client.state().lock().unwrap().rows[&day()].is_empty());
    assert!(outbox_opt(&mut conn, sub_days(day(), 1)).await.is_none());
}

#[tokio::test]
async fn delete_external_match_never_deletes_the_garmin_record() {
    let (_db, mut conn) = test_db().await;
    let local = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![json!({"samplePk": "external", "weight": 84500})]);
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert!(weight_service::delete_weight_log(&mut conn, local.id)
        .await
        .unwrap());
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, "empty");
    assert!(client.delete_calls().is_empty());
    assert_eq!(
        client.state().lock().unwrap().rows[&day()],
        vec![json!({"samplePk": "external", "weight": 84500})]
    );
    assert_eq!(outbox(&mut conn, day()).await.status, WEIGHT_EXPORT_DELETED);
}

#[tokio::test]
async fn delete_failure_keeps_cleanup_intent_and_recovers_without_post() {
    let (_db, mut conn) = test_db().await;
    let local = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    weight_service::delete_weight_log(&mut conn, local.id)
        .await
        .unwrap();
    client.state().lock().unwrap().fail_delete =
        Some(upstream("TimeoutError: delete outcome unknown"));
    let failed = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(failed.status, WEIGHT_EXPORT_DELETE_FAILED);
    assert_eq!(client.add_calls().len(), 1);

    client.state().lock().unwrap().fail_delete = None;
    let recovered = export_latest(&mut conn, &client, Some(add_mins(now(), 2)), true, false)
        .await
        .unwrap();
    assert_eq!(recovered.status, WEIGHT_EXPORT_DELETED);
    assert_eq!(client.add_calls().len(), 1);
    assert!(client.state().lock().unwrap().rows[&day()].is_empty());
}

#[tokio::test]
async fn deleting_unverified_post_never_claims_or_deletes_readback_record() {
    let (_db, mut conn) = test_db().await;
    let local = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]).with_no_response_pk();
    client.state().lock().unwrap().fail_readback =
        Some(upstream("RuntimeError: read-back unavailable"));
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);

    weight_service::delete_weight_log(&mut conn, local.id)
        .await
        .unwrap();
    assert!(outbox(&mut conn, day())
        .await
        .last_error
        .unwrap()
        .to_lowercase()
        .contains("deleted"));
    client.state().lock().unwrap().fail_readback = None;
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_UNVERIFIED);
    assert!(client.delete_calls().is_empty());
}

#[tokio::test]
async fn delete_same_day_correction_restores_prior_local_value() {
    let (_db, mut conn) = test_db().await;
    let prior = manual(&mut conn, 85.0, day()).await;
    let latest = manual(&mut conn, 84.0, day()).await;
    let client = FakeWeightClient::new(vec![]);
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert!(weight_service::delete_weight_log(&mut conn, latest.id)
        .await
        .unwrap());
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    let active = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, prior.id);
    assert!(!active.superseded);
    assert_eq!(result.status, WEIGHT_EXPORT_SENT);
    assert_eq!(client.delete_calls(), vec![("100".to_string(), day())]);
    assert_eq!(
        client.state().lock().unwrap().rows[&day()][0]["weight"],
        json!(85000.0)
    );
}

#[tokio::test]
async fn owned_small_local_correction_is_not_hidden_by_remote_tolerance() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.50, day()).await;
    let client = FakeWeightClient::new(vec![]);
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    manual(&mut conn, 84.54, day()).await;
    let result = export_latest(&mut conn, &client, Some(add_mins(now(), 1)), true, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_SENT);
    assert_eq!(client.add_calls().len(), 2);
    assert_ne!(client.add_calls()[0].1, client.add_calls()[1].1);
    assert!(client
        .add_calls()
        .iter()
        .all(|(_, dt)| { dt.subsec_nanosecond() / 1_000 > 0 }));
    assert_eq!(client.delete_calls(), vec![("100".to_string(), day())]);
    assert_eq!(
        client.state().lock().unwrap().rows[&day()][0]["weight"],
        json!(84540.0)
    );
}

#[tokio::test]
async fn status_card_prioritizes_unresolved_cleanup_over_newer_success() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    insert_outbox(
        &mut conn,
        sub_days(day(), 1),
        WEIGHT_EXPORT_DELETE_FAILED,
        85.0,
        sub_dt_days(now(), 1),
        Some(85.0),
        true,
        None,
    )
    .await;
    conn.execute(
        "UPDATE garmin_weight_exports SET last_error = ? WHERE date = ?",
        vec!["cleanup failed".into(), sub_days(day(), 1).into()],
    )
    .await
    .unwrap();
    let status = get_status(&mut conn).await.unwrap();
    assert_eq!(status.status.as_deref(), Some(WEIGHT_EXPORT_DELETE_FAILED));
    assert_eq!(status.date, Some(sub_days(day(), 1)));
    assert_eq!(status.last_error.as_deref(), Some("cleanup failed"));
}

#[tokio::test]
async fn alert_keeps_the_highest_priority_outstanding_issue() {
    let (_db, mut conn) = test_db().await;
    install_garmin_weight_hooks();
    let older = sub_days(day(), 1);
    insert_outbox(
        &mut conn,
        older,
        WEIGHT_EXPORT_DELETE_FAILED,
        85.0,
        sub_dt_days(now(), 1),
        Some(85.0),
        true,
        Some(add_hours(now(), 1)),
    )
    .await;
    conn.execute(
        "UPDATE garmin_weight_exports SET last_error = ? WHERE date = ?",
        vec!["owned cleanup failed".into(), older.into()],
    )
    .await
    .unwrap();
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    client.state().lock().unwrap().fail_fetch = Some(upstream("RuntimeError: new send failed"));
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_FAILED);
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert_eq!(alerts.len(), 1);
    let message = alerts[0].opt_str("message").unwrap_or_default();
    assert!(message.contains(&older.to_string()));
    assert!(message.contains("owned cleanup failed"));
    assert!(!message.contains("new send failed"));
}

#[tokio::test]
async fn deleting_a_conflicted_local_weight_resolves_its_alert() {
    let (_db, mut conn) = test_db().await;
    let local = manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![json!({"samplePk": "external", "weight": 85000})]);
    let result = export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_CONFLICT);
    assert!(!alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap()
        .is_empty());
    assert!(weight_service::delete_weight_log(&mut conn, local.id)
        .await
        .unwrap());
    assert!(alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(outbox(&mut conn, day()).await.status, WEIGHT_EXPORT_DELETED);
}

#[tokio::test]
async fn reactivating_skipped_intent_resets_the_entire_retry_state() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let row = reconcile_latest(&mut conn, Some(now()), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, WEIGHT_EXPORT_PENDING);
    conn.execute(
        "UPDATE garmin_weight_exports SET status = ?, attempts = 5, last_attempt_at = ?, \
         next_attempt_at = ?, last_error = ? WHERE id = ?",
        vec![
            WEIGHT_EXPORT_SKIPPED.into(),
            SqlVal::DateTime(now()),
            SqlVal::DateTime(add_hours(now(), 6)),
            "old failure".into(),
            row.id.into(),
        ],
    )
    .await
    .unwrap();
    let row = reconcile_latest(&mut conn, Some(now()), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, WEIGHT_EXPORT_PENDING);
    assert_eq!(row.attempts, 0);
    assert!(row.last_attempt_at.is_none());
    assert!(row.next_attempt_at.is_none());
    assert!(row.last_error.is_none());
}

#[tokio::test]
async fn watermark_bootstraps_from_newer_historical_outbox() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 85.0, sub_days(day(), 1)).await;
    insert_outbox(
        &mut conn,
        day(),
        WEIGHT_EXPORT_DELETED,
        84.5,
        now(),
        None,
        false,
        None,
    )
    .await;
    let result = reconcile_latest(&mut conn, Some(now()), None)
        .await
        .unwrap();
    assert!(result.is_none());
    let rows = conn
        .query_all("SELECT * FROM garmin_weight_exports", vec![])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].opt_str("status").as_deref(),
        Some(WEIGHT_EXPORT_DELETED)
    );
}

#[tokio::test]
async fn daily_weigh_in_parser_uses_individual_grams_not_average() {
    let rows = parse_daily_weigh_ins(&json!({
        "dateWeightList": [
            {"samplePk": 1, "weight": 84500},
            {"samplePk": 2, "weight": 84.0}
        ],
        "totalAverage": {"weight": 99999}
    }))
    .unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.sample_pk.clone(), r.weight_kg))
            .collect::<Vec<_>>(),
        vec![
            (Some("1".to_string()), Some(84.5)),
            (Some("2".to_string()), Some(84.0))
        ]
    );
}

#[test]
fn daily_weigh_in_parser_rejects_ambiguous_or_malformed_payloads() {
    assert!(parse_daily_weigh_ins(&serde_json::Value::Null).is_err());
    assert!(parse_daily_weigh_ins(&json!({"dateWeightList": [null]})).is_err());
    assert_eq!(parse_daily_weigh_ins(&json!({})).unwrap(), vec![]);
    assert_eq!(parse_daily_weigh_ins(&json!([])).unwrap(), vec![]);
}

#[tokio::test]
async fn deleting_after_owned_post_queues_remote_cleanup() {
    let (_db, mut conn) = test_db().await;
    let local = manual(&mut conn, 84.5, day()).await;
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    let client = FakeWeightClient::new(vec![]);
    export_latest(&mut conn, &client, Some(now()), false, false)
        .await
        .unwrap();
    weight_service::delete_weight_log(&mut conn, local.id)
        .await
        .unwrap();
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_DELETE_PENDING);
    assert!(row.weight_log_id.is_none());
    assert!(row.remote_owned);
    assert_eq!(row.remote_sample_pk.as_deref(), Some("100"));
}

#[tokio::test]
async fn export_job_disabled_never_constructs_client_and_unconfigured_keeps_state() {
    let (db, conn) = test_db().await;
    drop(conn);
    export_job_with_factory(&db, None, || {
        panic!("disabled export must not create a Garmin client")
    })
    .await
    .unwrap();

    let mut conn = db.acquire().await.unwrap();
    manual(&mut conn, 84.5, day()).await;
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    let mut row = outbox(&mut conn, day()).await;
    row.attempts = 3;
    row.last_error = Some("unchanged".to_string());
    conn.execute(
        "UPDATE garmin_weight_exports SET attempts = 3, last_error = ? WHERE id = ?",
        vec!["unchanged".into(), row.id.into()],
    )
    .await
    .unwrap();
    conn.commit().await.unwrap();
    drop(conn);

    let unconfigured = FakeWeightClient {
        state: Arc::new(std::sync::Mutex::new(FakeWeightState::default())),
        configured: false,
    };
    export_job(&db, None, &unconfigured).await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_PENDING);
    assert_eq!(row.attempts, 3);
    assert_eq!(row.last_error.as_deref(), Some("unchanged"));
    assert!(alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn weight_job_surfaces_token_cache_warnings() {
    struct WarningClient {
        inner: FakeWeightClient,
    }
    #[async_trait::async_trait]
    impl vitals_garmin::garmin_service::GarminWeightApi for WarningClient {
        fn is_configured(&self) -> bool {
            true
        }
        fn token_warnings(&self) -> Vec<String> {
            vec!["token store unavailable".to_string()]
        }
        async fn fetch_daily_weigh_ins(
            &self,
            on_date: Date,
        ) -> Result<serde_json::Value, GarminError> {
            self.inner.fetch_daily_weigh_ins(on_date).await
        }
        async fn add_weigh_in(
            &self,
            weight_kg: f64,
            measured_at: DateTime,
        ) -> Result<serde_json::Value, GarminError> {
            self.inner.add_weigh_in(weight_kg, measured_at).await
        }
        async fn delete_weigh_in(
            &self,
            sample_pk: &str,
            on_date: Date,
        ) -> Result<serde_json::Value, GarminError> {
            self.inner.delete_weigh_in(sample_pk, on_date).await
        }
    }
    let (db, conn) = test_db().await;
    drop(conn);
    let mut conn = db.acquire().await.unwrap();
    manual(&mut conn, 84.5, day()).await;
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    conn.commit().await.unwrap();
    drop(conn);
    let client = WarningClient {
        inner: FakeWeightClient::new(vec![]),
    };
    export_job(&db, None, &client).await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert!(alerts.iter().any(|a| {
        a.opt_str("alert_key").as_deref() == Some(vitals_garmin::garmin_service::TOKEN_ALERT_KEY)
            && a.opt_str("message")
                .unwrap_or_default()
                .contains("token store unavailable")
    }));
}

#[tokio::test]
async fn disabling_cancels_fresh_preflights_and_converts_delete_checks() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    let client = FakeWeightClient::new(vec![]);
    client.state().lock().unwrap().fail_fetch = Some(upstream("RuntimeError: Garmin unavailable"));
    export_latest(&mut conn, &client, Some(now()), false, true)
        .await
        .unwrap();
    assert_eq!(outbox(&mut conn, day()).await.status, WEIGHT_EXPORT_FAILED);
    assert!(!alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap()
        .is_empty());

    set_enabled(&mut conn, false, Some(now())).await.unwrap();
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_SKIPPED);
    assert_eq!(row.attempts, 0);
    assert!(row.next_attempt_at.is_none());
    assert!(row.last_error.is_none());
    assert!(alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap()
        .is_empty());

    conn.execute(
        "UPDATE garmin_weight_exports SET status = ?, next_attempt_at = ? WHERE id = ?",
        vec![
            WEIGHT_EXPORT_DELETE_CHECKING.into(),
            SqlVal::DateTime(add_mins(now(), 5)),
            row.id.into(),
        ],
    )
    .await
    .unwrap();
    set_enabled(&mut conn, false, Some(now())).await.unwrap();
    let row = outbox(&mut conn, day()).await;
    assert_eq!(row.status, WEIGHT_EXPORT_DELETE_PENDING);
    assert!(row.next_attempt_at.is_none());
}

#[tokio::test]
async fn send_now_checks_enabled_config_and_redis_busy_lock() {
    let (_db, mut conn) = test_db().await;
    manual(&mut conn, 84.5, day()).await;
    let client = FakeWeightClient::new(vec![]);
    let result = send_now(&mut conn, None, &client).await.unwrap();
    assert_eq!(result.status, "disabled");
    assert!(!result.sent);

    set_enabled(&mut conn, true, Some(now())).await.unwrap();
    assert_eq!(outbox(&mut conn, day()).await.status, WEIGHT_EXPORT_PENDING);
    let unconfigured = FakeWeightClient {
        state: Arc::new(std::sync::Mutex::new(FakeWeightState::default())),
        configured: false,
    };
    let result = send_now(&mut conn, None, &unconfigured).await.unwrap();
    assert_eq!(result.status, "unconfigured");

    let redis = vitals_runtime::RedisHandle::memory();
    redis
        .set("scheduler:lock:garmin_weight_export", "other-worker")
        .await;
    let result = send_now(&mut conn, Some(&redis), &client).await.unwrap();
    assert_eq!(result.status, "busy");
    assert!(client.add_calls().is_empty());

    redis.del("scheduler:lock:garmin_weight_export").await;
    let result = send_now_at(&mut conn, Some(&redis), &client, Some(now()))
        .await
        .unwrap();
    assert_eq!(result.status, WEIGHT_EXPORT_SENT);
    assert!(result.sent);
    assert_eq!(client.add_calls().len(), 1);
}

#[tokio::test]
async fn pulse_job_respects_disabled_pulse_setting() {
    let (db, conn) = test_db().await;
    drop(conn);
    let mut conn = db.acquire().await.unwrap();
    vitals_settings::prefs::set_prefs(&mut conn, json!({"pulse_seconds": 0}))
        .await
        .unwrap();
    drop(conn);
    let client = FakeGarmin::new();
    pulse_job(&db, None, &client).await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    assert!(get_daily(&mut conn, today_local()).await.unwrap().is_none());
}

#[test]
fn integration_client_implements_service_traits() {
    fn assert_api<T: vitals_garmin::garmin_service::GarminApi>() {}
    fn assert_weight_api<T: vitals_garmin::garmin_service::GarminWeightApi>() {}
    assert_api::<vitals_integrations::garmin::GarminClient>();
    assert_weight_api::<vitals_integrations::garmin::GarminClient>();
}

fn assert_marker(dt: &DateTime) {
    let micro = dt.subsec_nanosecond() / 1_000;
    assert!(micro > 0);
    assert_eq!(micro % 1000, 0);
}
